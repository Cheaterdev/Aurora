# Aurora REST API

Everything the web pages do is also available as JSON under `/api/v1`. The
agent-facing counterpart is the MCP endpoint, see [mcp.md](mcp.md). The route
table below is checked against the router by a test
(`crates/aurora/tests/api_routes.rs`): a route that is registered but not
documented here, or documented but not registered, fails the build. A running
server lists the same table at `GET /api/v1`.

## Authentication

Every endpoint except `POST /api/v1/setup` and `POST /api/v1/auth/sign-in`
needs credentials. Two ways to present them; if an `Authorization` header is
present only it is considered.

* **API key**: `Authorization: Bearer aur_...`. Keys belong to a user (a human
  or an agent user), are shown once when created or rotated, and have a
  scope:
  * `write` (the default) may use every method the user may use.
  * `read` may only use `GET` and `HEAD`; anything else is `403`.
* **Session cookie**: `aurora_session`, set by `POST /api/v1/auth/sign-in`
  (`HttpOnly`, `SameSite=Lax`). When the server runs with TLS, or its public
  URL is `https://`, the cookie is `Secure` and is named
  `__Host-aurora_session` instead (see "Secure defaults" in
  `docs/operations.md`). A request that is not `GET`/`HEAD` and
  authenticates with the cookie must also carry `X-Requested-With: aurora`
  (CSRF protection), otherwise `403`. Bearer requests do not need it.

Missing, malformed, unknown, revoked or expired credentials: `401` with
`WWW-Authenticate: Bearer`.

**Rate limits.** Too many failed sign-ins for a user name or from an address,
and too many calls with one key (or from one address without valid
credentials), are answered `429` with a `Retry-After` header (seconds). Repeat
the request after that time. A limit never says whether a user name exists.

Permissions are those of the key's user. Humans have no per-project
permissions: any user who may write may change any project, comment, link or
document. What is restricted: listing and creating users and managing other
users' keys are owner only; editing or deleting a comment is for its author
and the owner. Every change records the key's user as the actor of its event.
A key can only act as its own user; there is no way to act as another one.

**Registered agents are restricted.** An agent user that has an entry in the
agent registry (`/api/v1/agents`) may only use the projects on its allow-list:

* Any route under `/api/v1/projects/{key}` for another project (or an unknown
  one: the answer is the same) is `403 {"error": "this agent may not access
  project KEY"}`.
* `GET /api/v1/projects` and `GET /api/v1/search` list only allowed projects;
  `GET /api/v1/events` only their events (events without a project are not
  shown); naming another project in `project` is the `403` above.
* `POST /api/v1/projects`, the consumers endpoints and the live stream
  `/events/stream` are `403` for it. The web pages are `403` for its key.
* If the agent is disabled, every call is `403 {"error": "agent is disabled"}`
  except `GET /api/v1/auth/me`.

The key of a run that a workflow node started is limited further: every call
needs a right of the node and has to be inside its scope, otherwise it is `403`
naming the node and what is missing. A run that such a run sets off by a mention
or an assignment, or that an automation starts in answer to it, is limited the
same way, and the events written by a limited run, or by an automation answering
one, say so in `payload.set_off_under`. See "Rights and scope" in
`docs/workflows.md`.

Humans, and agent users without a registry entry, are not restricted by any
of this. Deleting the entry lifts the restriction, and an agent user created
with `POST /api/v1/users` stays unrestricted until it is registered.
`GET /api/v1/auth/me` has `"agent": null` or `{id, enabled, projects}`.

## Conventions

* Requests with a body are JSON with `Content-Type: application/json`.
  Unknown fields are rejected.
* Errors are `{"error": "<what to fix>"}` with a status code; see Errors.
* `201` for creates, `200` with a body for reads and updates, `204` with no
  body for deletes.
* Times are Unix milliseconds (`created`, `updated`, ...). Initiative target
  dates are calendar dates `YYYY-MM-DD`.
* Projects are addressed by their key (`DEMO`), issues by project key and
  number (`/projects/DEMO/issues/12`, identifier `DEMO-12`), everything else
  (columns, labels, comments, links, initiatives, documents, keys) by numeric
  `id`. Fields named `..._id` are ids, `parent` on an issue is an issue number,
  `parent` on a document is a document id.
* A `PATCH` changes only the fields present; `null` clears the fields that
  can be cleared (said per endpoint). A write that changes nothing writes
  nothing and emits no event.
* Pagination: see Pagination.
* Every change and its event are committed in one transaction.
* Changing requests can be made safe to repeat with a request id, see
  Idempotency.

## Idempotency

A client that does not know whether a change was applied (a timeout, a lost
connection, a crash on either side) can send the same request again without
applying it twice.

* **Header.** `Idempotency-Key: <id>` on a `POST`, `PUT`, `PATCH` or `DELETE`.
  The id is 8 to 128 characters of `A-Z a-z 0-9 . _ : -` (`422` otherwise);
  generate a fresh one per intended change, for example a UUID. It is optional:
  a request without one behaves exactly as it always did. On a read the header
  is ignored. The MCP endpoint takes the same thing as the argument
  `request_id` of its write tools (see [mcp.md](mcp.md)); both share one log.
* **Repeating.** The same id with the same request (method, path and query,
  and the JSON body compared by value, so key order and spacing do not matter)
  returns the original status and body again with the response header
  `Idempotent-Replay: true`. Nothing is changed and no event is written; a
  `204` stays `204`. The first response has no such header.
* **Different request.** The same id with another method, path, query or body
  is `422 {"error": "request id was already used for a different request"}`
  and changes nothing.
* **Whose id.** An id belongs to the user of the credentials: two users may use
  the same id independently. A replay still needs valid credentials, but the
  user's rights are not evaluated again; the stored answer is returned.
* **Crash safety.** The id and the response are written in the same database
  transaction as the change and its event, so after a crash either all of
  them are there or none: a retry then applies the change once. Two requests
  with the same id sent at the same time are applied one after the other; the
  second one is a replay.
* **What is remembered.** Only successful (`2xx`) results. A request that
  failed (`4xx`, `5xx`) changed nothing and leaves no trace, so a retry after
  fixing the request, or after a transient failure, runs again. A request
  body is read in full before it is handled when the header is present, at
  most 2 MiB (`413`).
* **Retention.** An id is remembered for 7 days; a repeat after that is a new
  request and is applied. Expired ids are deleted in batches of at most 500 at
  start-up and then every hour, never in the path of a user's write. The period
  can be changed with `--request-retention-days <n>` (env
  `AURORA_REQUEST_RETENTION_DAYS`, 1 to 3650); it is not in the usage text.
* **Large responses.** A response larger than 256 KiB is not stored. The id is
  still remembered, and a repeat returns the original status with
  `{"replayed": true, "note": "original response too large to replay"}` and
  `Idempotent-Replay: true`; read the object again with a `GET`.
* **One-time keys.** `POST /keys`, `POST /keys/{id}/rotate` and `POST /agents`
  with `"create_key": true` return a secret that is shown once. The secret is
  never stored, so a replay returns the same body with `"key": null`,
  `"key_replayed": true` and a `"message"` saying that the key was shown once
  (the listed `prefix` is omitted too; no text that looks like a key is kept).
  If the first response was lost, rotate the key (or create another) with a new
  id.
  `POST /workers/pairing-codes` and `POST /worker/pair` work the same way with
  their one-time `"code"` and `"key"`.
* **Not covered.** `POST /setup` and `POST /auth/sign-in` (public, no id),
  `POST /auth/sign-out`, `POST /projects/{key}/documents/preview` and
  `POST /agents/{id}/prompt-preview` and `POST /extensions/self/ack` (nothing to repeat): the header is ignored
  there, even a malformed one. The web pages'
  forms use session cookies and do not take ids.

## Errors

Every error from a route under `/api/v1` is JSON with one field,
`{"error": "<what to fix>"}`, and an HTTP status. The text says what is wrong in
words and never contains a secret. Examples seen on a running server:

```text
401  {"error":"authentication required"}            (no credentials)
401  {"error":"invalid credentials"}                (unknown, revoked or rotated key)
403  {"error":"this key has read scope and cannot change anything"}
404  {"error":"project not found"}
415  {"error":"expected a JSON body (Content-Type: application/json)"}
422  {"error":"title must be 1-300 characters"}
422  {"error":"invalid JSON body: ... unknown field `bogus`, expected one of `title`, ..."}
429  {"error":"too many failed sign-ins; try again later"}      + Retry-After: 900
```

| Status | Meaning |
|---|---|
| `400` | A path segment is malformed, for example `/issues/abc`. This one answers with a plain text message, not the JSON object. |
| `401` | No valid credentials. Has `WWW-Authenticate: Bearer`. |
| `403` | Credentials are valid but not enough: a `read` key making a change, a role (owner only, a person only), a registered agent outside its projects, an extension without the permission (named in the message), or a cookie request without `X-Requested-With: aurora`. |
| `404` | `"<thing> not found"`. A path that is not a route at all answers `404` with an empty body. |
| `405` | The path exists but not for this method; empty body. |
| `409` | A conflict: a duplicate, a cycle, a document edited since `base_revision`, a rule that refused a move. A refused move also has a `refusal` object (see Completion policy). |
| `413` | The body is too large (2 MiB when a request id is sent). |
| `415` | A body without `Content-Type: application/json`. |
| `422` | The body, query or a value is invalid, including a malformed JSON body, an unknown field and a bad request id. |
| `429` | A rate limit; has `Retry-After`. See Rate limits. |
| `500` | `{"error":"internal server error"}`. Nothing is half applied: a change and its event are one transaction. |
| `503` | A part of the server is not available, for example runs on a server started without a runner. |

A client should treat `4xx` as "do not repeat unchanged" (except `429`), and
`5xx` or a lost connection as "repeat with the same request id".

## Request ids

The request id of a write is the `Idempotency-Key` header, described under
Idempotency. A response carries no id of its own; the key is the client's
handle. The same id is the `request_id` argument of the MCP write tools.

## Pagination

Lists that can grow are paged. The others (projects, columns, issue types,
labels, links, comments of one issue, contexts, agents) return everything.

| Endpoint | Paging | Default / maximum `limit` |
|---|---|---|
| `GET /projects/{key}/issues` | `limit`, `offset`; answers `total`, `limit`, `offset` | 50 / 200 |
| `GET /runs` | `limit`, `offset` | 50 / 200 |
| `GET /search` | `limit`, `offset`; answers `total`, `total_capped` | 20 / 100 |
| `GET /projects/{key}/issues/{number}/events` | `limit`; newest events, oldest first | 50 / 500 |
| `GET /events`, `GET /consumers/{name}/events` | cursor: `after` (event id), `limit` | 100 / 500 |
| `GET /extensions/self/events` | cursor: `after`, `limit`; answers `through` and `more` | 100 / 500 |
| automation firings, webhook deliveries | `before` (an id) and `limit`; answers `next_before` while older entries remain | 50 / 200 |
| `GET /runs/{id}/transcript` | `after` (byte offset), `limit` (bytes); answers `next` and `done` | 65536 / 262144 |

A `limit` above the maximum is reduced to it, and the answer says the value used
(`?limit=9999` on issues answered `"limit":200`). A `limit` that is not a number
is `422`. To read a whole list, repeat with the next `offset`, or with the last
id as `after` or `before`, until fewer than `limit` items come back (or `more`
is false). The MCP tools use `limit`, `offset` and `next_offset`.

## Rate limits

Limits are per process and in memory; a restart clears them. `0` turns one off
(see [configuration.md](configuration.md)).

| What is counted | Default | Over the limit |
|---|---|---|
| Calls per minute per key (a session counts as its user; MCP calls count too) | 600 | `429` `{"error":"too many requests; slow down and retry later"}`, `Retry-After` in seconds |
| Calls per minute per address, without valid credentials | 120 | `429` |
| Failed sign-ins per user name, 15 minutes | 5 | `429`, `Retry-After: 900` |
| Failed sign-ins per address, 15 minutes | 20 | `429` |

Wait the number of seconds in `Retry-After`, then repeat the request (a rate
limit answer changed nothing, so the same request id is fine). A locked sign-in
is refused before the password is checked, so the answer never tells whether a
user name exists. Checked with `--api-rate-per-key 5`: the sixth call in a minute
answered `429` with `retry-after: 11`.

## Versioning

* The REST API is under `/api/v1`; the `v1` is the version of the API.
  `GET /api/v1` lists the routes and also shows the server's own release
  version (`"version":"0.1.0"`), which is not the API version.
* Within `v1` changes only add: new routes, new optional request fields, new
  fields in answers and event payloads, new event kinds. Nothing is removed or
  changes meaning. Write clients that ignore fields and event kinds they do not
  know. Requests are strict the other way: an unknown request field is `422`, so
  a misspelled field is never ignored silently.
* A breaking change would be a new prefix (`/api/v2`) served beside `/api/v1`
  for a stated period.
* Extensions have their own contract version, `api_version`, see
  [extensions.md](extensions.md). It is currently 1 for both.
* The data file has a schema version (`GET /health` shows `schema_version`);
  migrations only go forward, see [install.md](install.md).

## Route index

Every route, by area, with who may call it. The sections below describe each
one; a test checks that this table holds exactly the routes the server serves.

**Who** values:

* **Public**: no credentials.
* **Any**: any valid credentials. A key with `read` scope may use the `GET`
  routes only. A registered agent sees only its allowed projects.
* **Writer**: a key with `write` scope. A registered agent is limited to its
  allowed projects and, where the note says so, refused.
* **Person**: the owner, or a member. An agent's key gets `403`.
* **Owner**: the owner only.

**Extension** is the permission an extension's key needs; `-` means extensions
cannot call the route at all (`403`). Extensions are never allowed on the users,
keys, agents, consumers, search, transcripts and project-settings routes.

### Authentication, keys and users

[Authentication endpoints](#authentication-endpoints), [Keys and users](#keys-and-users)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/` | Any | - |
| POST | `/setup` | Public; `409` once an owner exists | - |
| POST | `/auth/sign-in` | Public | - |
| POST | `/auth/sign-out` | Any | - |
| GET | `/auth/me` | Any | always allowed |
| GET | `/keys` | Any (your own keys; another user's: Owner) | - |
| POST | `/keys` | Writer (for yourself; for another user: Owner) | - |
| DELETE | `/keys/{id}` | Writer (your own key; any key: Owner) | - |
| POST | `/keys/{id}/rotate` | Writer (your own key; any key: Owner) | - |
| GET | `/users` | Owner | - |
| POST | `/users` | Owner | - |

### Workers

[Workers](#workers)

| Method | Path | Who | Extension |
|---|---|---|---|
| POST | `/worker/pair` | Public; the pairing code is the credential | - |
| GET | `/workers` | Owner | - |
| POST | `/workers/pairing-codes` | Owner | - |
| POST | `/workers/{id}/revoke` | Owner | - |
| POST | `/worker/poll` | Worker key only | - |
| POST | `/worker/runs/{id}/started` | Worker key only | - |
| POST | `/worker/runs/{id}/finish` | Worker key only | - |
| POST | `/worker/runs/{id}/output` | Worker key only | - |
| POST | `/worker/builds/{id}/started` | Worker key only | - |
| POST | `/worker/builds/{id}/finish` | Worker key only | - |
| POST | `/worker/builds/{id}/output` | Worker key only | - |

### Projects, columns, issue types and labels

[Projects](#projects), [Intake gate](#intake-gate),
[Completion policy](#completion-policy), [Test definitions](#test-definitions),
[Validation policy](#validation-policy), [Validation runs](#validation-runs)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/projects` | Any | issues.read |
| POST | `/projects` | Writer (not a registered agent) | - |
| GET | `/projects/{key}` | Any | issues.read |
| PATCH | `/projects/{key}` | Writer (`repo_path`, `base_branch`, `repo_url`: Owner) | - |
| GET | `/projects/{key}/completion-policy` | Any | - |
| PATCH | `/projects/{key}/completion-policy` | Owner | - |
| GET | `/projects/{key}/test-definitions` | Any | - |
| POST | `/projects/{key}/test-definitions` | Owner | - |
| GET | `/projects/{key}/test-definitions/{id}` | Any | - |
| PATCH | `/projects/{key}/test-definitions/{id}` | Owner | - |
| DELETE | `/projects/{key}/test-definitions/{id}` | Owner | - |
| GET | `/projects/{key}/validation-policy` | Any | - |
| GET | `/projects/{key}/issues/{number}/validation-policy` | Any | - |
| GET | `/projects/{key}/validation-runs` | Any | - |
| POST | `/projects/{key}/validation-runs` | Owner | - |
| GET | `/projects/{key}/validation-runs/{id}` | Any | - |
| POST | `/projects/{key}/issues/{number}/validation-runs` | Owner | - |
| GET | `/projects/{key}/intake` | Any | - |
| PATCH | `/projects/{key}/intake` | Owner | - |
| GET | `/projects/{key}/integration` | Any | - |
| PUT | `/projects/{key}/integration` | Owner | - |
| GET | `/projects/{key}/review-requirement` | Any | - |
| PUT | `/projects/{key}/review-requirement` | Owner | - |
| GET | `/projects/{key}/validation-requirement` | Any | - |
| PUT | `/projects/{key}/validation-requirement` | Owner | - |
| GET | `/projects/{key}/agent-approvals` | Any | - |
| PUT | `/projects/{key}/agent-approvals` | Owner | - |
| GET | `/projects/{key}/columns` | Any | issues.read |
| POST | `/projects/{key}/columns` | Writer | - |
| PUT | `/projects/{key}/columns/order` | Writer | - |
| PATCH | `/projects/{key}/columns/{id}` | Writer | - |
| DELETE | `/projects/{key}/columns/{id}` | Writer | - |
| GET | `/projects/{key}/issue-types` | Any | issues.read |
| POST | `/projects/{key}/issue-types` | Writer | - |
| PATCH | `/projects/{key}/issue-types/{id}` | Writer | - |
| DELETE | `/projects/{key}/issue-types/{id}` | Writer | - |
| GET | `/projects/{key}/labels` | Any | issues.read |
| POST | `/projects/{key}/labels` | Writer | - |
| PATCH | `/projects/{key}/labels/{id}` | Writer | - |
| DELETE | `/projects/{key}/labels/{id}` | Writer | - |

### Issues, links and comments

[Issues](#issues), [Links](#links), [Comments](#comments)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/projects/{key}/issues` | Any | issues.read |
| POST | `/projects/{key}/issues` | Writer | issues.write |
| POST | `/projects/{key}/idea-cards` | Person | - |
| GET | `/projects/{key}/issues/{number}` | Any | issues.read |
| PATCH | `/projects/{key}/issues/{number}` | Writer | issues.write |
| POST | `/projects/{key}/issues/{number}/move` | Writer (an agent's move to a completed column is held to the completion policy) | issues.write |
| PATCH | `/projects/{key}/issues/{number}/readiness` | Writer (a card waiting for triage: a person or the triage agent) | - |
| POST | `/projects/{key}/issues/{number}/triage` | A person or the triage agent | - |
| GET | `/projects/{key}/issues/{number}/blocks` | Any | - |
| GET | `/projects/{key}/issues/{number}/removal` | Any | - |
| POST | `/projects/{key}/issues/{number}/removal` | Writer (options: a person, the triage agent or a removal review run; decisions: a person) | - |
| GET | `/projects/{key}/issues/{number}/confirmation` | Any | - |
| PUT | `/projects/{key}/issues/{number}/confirmation` | Person | - |
| POST | `/projects/{key}/issues/{number}/confirmation/confirm` | Person | - |
| POST | `/projects/{key}/issues/{number}/confirmation/send-back` | Person | - |
| POST | `/projects/{key}/issues/{number}/archive` | Writer | issues.write |
| POST | `/projects/{key}/issues/{number}/unarchive` | Writer | issues.write |
| GET | `/projects/{key}/issues/{number}/events` | Any | issues.read |
| GET | `/projects/{key}/issues/{number}/change` | Any | issues.read |
| GET | `/projects/{key}/issues/{number}/change/files` | Any | issues.read |
| GET | `/projects/{key}/issues/{number}/change/diff` | Any | issues.read |
| POST | `/projects/{key}/issues/{number}/change/integrate` | Person, or a coordinator agent of the project | - |
| POST | `/projects/{key}/issues/{number}/change/review-override` | Owner | - |
| POST | `/projects/{key}/issues/{number}/change/validation-override` | Owner | - |
| POST | `/projects/{key}/issues/{number}/change/paths-override` | Owner | - |
| GET | `/projects/{key}/issues/{number}/change/reviews` | Any | issues.read |
| POST | `/projects/{key}/issues/{number}/change/reviews` | Writer | - |
| GET | `/projects/{key}/issues/{number}/change/reviews/{review}` | Any | issues.read |
| POST | `/projects/{key}/issues/{number}/change/reviews/{review}/reviewers` | Writer | - |
| POST | `/projects/{key}/issues/{number}/change/reviews/{review}/decisions` | Writer; see the rules below | - |
| GET | `/projects/{key}/issues/{number}/change/reviews/{review}/comments` | Any | issues.read |
| POST | `/projects/{key}/issues/{number}/change/reviews/{review}/comments` | Writer | - |
| PATCH | `/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}` | The comment's author, or the owner | - |
| POST | `/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/resolve` | Writer; see the rules below | - |
| POST | `/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/reopen` | Writer; see the rules below | - |
| GET | `/projects/{key}/issues/{number}/links` | Any | issues.read |
| POST | `/projects/{key}/issues/{number}/links` | Writer | links.write |
| DELETE | `/projects/{key}/links/{id}` | Writer | links.write |
| POST | `/projects/{key}/issues/{number}/follow-ups` | Writer | - |
| GET | `/projects/{key}/dependency-graph` | Any | issues.read |
| GET | `/projects/{key}/issues/{number}/areas` | Any | issues.read |
| PUT | `/projects/{key}/issues/{number}/areas` | Writer | issues.write |
| GET | `/projects/{key}/areas` | Any | issues.read |
| GET | `/projects/{key}/contexts` | Any | - |
| POST | `/projects/{key}/contexts` | Owner | - |
| POST | `/projects/{key}/contexts/import` | Owner | - |
| PUT | `/projects/{key}/contexts/{id}` | Owner; the owning agent team with `manage_contexts` | - |
| GET | `/projects/{key}/contexts/{id}/versions` | Person; the owning agent team | - |
| POST | `/projects/{key}/contexts/{id}/approve` | Owner | - |
| PUT | `/projects/{key}/contexts/{id}/agents/{agent}` | Owner | - |
| GET | `/projects/{key}/shared-paths` | Any | - |
| PUT | `/projects/{key}/shared-paths` | Owner | - |
| GET | `/projects/{key}/notes` | Any | - |
| PUT | `/projects/{key}/notes` | Owner | - |
| DELETE | `/projects/{key}/notes` | Owner | - |
| GET | `/projects/{key}/parallel` | Any | issues.read |
| GET | `/projects/{key}/mention-candidates` | A person signed in with a session | - |
| GET | `/projects/{key}/issues/{number}/comments` | Any | comments.read |
| POST | `/projects/{key}/issues/{number}/comments` | Writer | comments.write |
| GET | `/projects/{key}/comments/{id}` | Any | comments.read |
| PATCH | `/projects/{key}/comments/{id}` | Writer (the author, or Owner) | comments.write |
| DELETE | `/projects/{key}/comments/{id}` | Writer (the author, or Owner) | comments.write |
| GET | `/projects/{key}/issues/{number}/artifacts` | Any | - |
| POST | `/projects/{key}/issues/{number}/artifacts` | Writer | - |
| GET | `/projects/{key}/artifacts/{id}` | Any | - |
| POST | `/projects/{key}/artifacts/{id}/revisions` | Writer | - |
| GET | `/projects/{key}/artifacts/{id}/revisions/{number}/content` | Any | - |
| GET | `/projects/{key}/artifacts/{id}/revisions/{number}/review` | Any | - |
| POST | `/projects/{key}/artifacts/{id}/revisions/{number}/review` | Writer | - |
| GET | `/projects/{key}/artifacts/{id}/revisions/{number}/comments` | Any | - |
| POST | `/projects/{key}/artifacts/{id}/revisions/{number}/comments` | Writer | - |
| GET | `/settings/artifacts` | Any | - |
| PUT | `/settings/artifacts` | Owner | - |
| GET | `/settings/threads` | Any | - |
| PUT | `/settings/threads` | Owner | - |
| GET | `/projects/{key}/artifacts/retention` | Any | - |
| PUT | `/projects/{key}/artifacts/retention` | Owner | - |
| POST | `/projects/{key}/artifacts/retention/run` | Owner | - |

### Cycles

[Cycles](#cycles)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/projects/{key}/cycles` | Any | - |
| POST | `/projects/{key}/cycles` | Owner | - |
| GET | `/projects/{key}/cycles/{id}` | Any | - |
| PATCH | `/projects/{key}/cycles/{id}` | Owner | - |
| GET | `/projects/{key}/cycles/{id}/check` | Any | - |
| POST | `/projects/{key}/cycles/{id}/state` | Owner | - |
| PUT | `/projects/{key}/issues/{number}/cycle` | Owner | - |
| GET | `/projects/{key}/cycle-requirement` | Any | - |
| PUT | `/projects/{key}/cycle-requirement` | Owner | - |
| GET | `/projects/{key}/coordinator` | Any | - |
| PUT | `/projects/{key}/coordinator` | Owner | - |
| GET | `/projects/{key}/coordinator/calls` | Any | - |
| POST | `/projects/{key}/coordinator/calls` | Owner | - |
| PUT | `/projects/{key}/coordinator/proposals/{number}` | Owner | - |

### Initiatives and documents

[Initiatives](#initiatives), [Documents](#documents)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/projects/{key}/initiatives` | Any | - |
| POST | `/projects/{key}/initiatives` | Writer | - |
| GET | `/projects/{key}/initiatives/{id}` | Any | - |
| PATCH | `/projects/{key}/initiatives/{id}` | Writer | - |
| DELETE | `/projects/{key}/initiatives/{id}` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/approve` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/requirements` | Writer | - |
| PATCH | `/projects/{key}/initiatives/{id}/requirements/{requirement}` | Writer | - |
| DELETE | `/projects/{key}/initiatives/{id}/requirements/{requirement}` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/requirements/{requirement}/move` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/links` | Writer | - |
| DELETE | `/projects/{key}/initiatives/{id}/links/{link}` | Writer | - |
| GET | `/projects/{key}/initiatives/{id}/proposal` | Any | - |
| POST | `/projects/{key}/initiatives/{id}/proposal` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/proposal/accept` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/proposal/refuse` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/questions` | Writer | - |
| GET | `/projects/{key}/initiatives/{id}/discovery` | Any | - |
| POST | `/projects/{key}/initiatives/{id}/discovery` | Writer | - |
| POST | `/projects/{key}/initiatives/{id}/plan-again` | Writer | - |
| GET | `/projects/{key}/ideas` | Any | - |
| POST | `/projects/{key}/ideas` | Writer | - |
| GET | `/projects/{key}/ideas/{number}` | Any | - |
| PATCH | `/projects/{key}/ideas/{number}` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/stage` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/requirements` | Writer | - |
| PATCH | `/projects/{key}/ideas/{number}/requirements/{id}` | Writer | - |
| DELETE | `/projects/{key}/ideas/{number}/requirements/{id}` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/links` | Writer | - |
| DELETE | `/projects/{key}/ideas/{number}/links/{id}` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/documents` | Writer | - |
| DELETE | `/projects/{key}/ideas/{number}/documents/{id}` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/open-tasks` | Writer | - |
| GET | `/projects/{key}/ideas/{number}/proposal` | Any | - |
| POST | `/projects/{key}/ideas/{number}/proposal` | Writer | - |
| GET | `/projects/{key}/ideas/{number}/discovery` | Any | - |
| POST | `/projects/{key}/ideas/{number}/discovery` | Writer | - |
| GET | `/projects/{key}/ideas/{number}/evaluation` | Any | - |
| POST | `/projects/{key}/ideas/{number}/evaluation` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/evaluation/{id}/confirm` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/questions` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/proposal/accept` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/proposal/refuse` | Writer | - |
| POST | `/projects/{key}/ideas/{number}/plan-again` | Writer | - |
| PUT | `/projects/{key}/ideas/{number}/auto-accept` | Writer | - |
| DELETE | `/projects/{key}/ideas/{number}/auto-accept` | Writer | - |
| GET | `/projects/{key}/idea-links` | Any | - |
| GET | `/projects/{key}/idea-approvers` | Any | - |
| PUT | `/projects/{key}/idea-approvers/{user}` | Writer | - |
| DELETE | `/projects/{key}/idea-approvers/{user}` | Writer | - |
| GET | `/projects/{key}/documents` | Any | documents.read |
| POST | `/projects/{key}/documents` | Writer | documents.write |
| POST | `/projects/{key}/documents/preview` | Writer | documents.read |
| GET | `/projects/{key}/documents/{id}` | Any | documents.read |
| PATCH | `/projects/{key}/documents/{id}` | Writer | documents.write |
| POST | `/projects/{key}/documents/{id}/move` | Writer | documents.write |
| POST | `/projects/{key}/documents/{id}/archive` | Writer | documents.write |
| POST | `/projects/{key}/documents/{id}/unarchive` | Writer | documents.write |
| GET | `/projects/{key}/documents/{id}/revisions` | Any | documents.read |
| GET | `/projects/{key}/documents/{id}/revisions/{number}` | Any | documents.read |
| POST | `/projects/{key}/documents/{id}/restore` | Writer | documents.write |
| POST | `/projects/{key}/documents/{id}/links` | Writer | documents.write |
| DELETE | `/projects/{key}/documents/{id}/links/{link_id}` | Writer | documents.write |

### Teams

[Teams](#teams)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/teams` | Any | - |
| POST | `/teams` | Owner | - |
| GET | `/teams/{team}` | Any | - |
| PATCH | `/teams/{team}` | Owner | - |
| GET | `/projects/{key}/teams/{team}/base` | Person | - |
| GET | `/projects/{key}/teams/{team}/base/message` | Person | - |
| POST | `/projects/{key}/teams/{team}/base/build` | Person | - |
| GET | `/projects/{key}/teams/{team}/base/build/{id}` | Person | - |
| GET | `/projects/{key}/teams/{team}/base/build/{id}/transcript` | Person | - |
| POST | `/projects/{key}/teams/{team}/base/build/{id}/cancel` | Person | - |
| POST | `/projects/{key}/teams/{team}/base/approve` | Person | - |
| DELETE | `/projects/{key}/teams/{team}/base/{id}` | Person | - |
| GET | `/settings/team-bases` | Any | - |
| PUT | `/settings/team-bases` | Owner | - |

### Agents, templates and contexts

[Agents](#agents), [Prompt templates](#prompt-templates), [Agent contexts](#agent-contexts)

"Agent" in the Who column means the agent's own key, for its own entry.

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/agents` | Any (redacted unless Owner) | - |
| POST | `/agents` | Owner | - |
| GET | `/agents/{id}` | Any (redacted unless Owner) | - |
| PATCH | `/agents/{id}` | Owner | - |
| DELETE | `/agents/{id}` | Owner | - |
| POST | `/agents/{id}/enable` | Owner | - |
| POST | `/agents/{id}/disable` | Owner | - |
| GET | `/agents/{id}/templates` | Owner | - |
| PUT | `/agents/{id}/templates` | Owner | - |
| DELETE | `/agents/{id}/templates/{template_id}` | Owner | - |
| POST | `/agents/{id}/prompt-preview` | Person | - |
| PUT | `/agents/{id}/chat-rules` | Owner | - |
| GET | `/prompt/variables` | Any | - |
| GET | `/agents/{id}/contexts` | Any (an agent: its own) | - |
| POST | `/agents/{id}/contexts` | Person; an agent with `manage_contexts` for itself | - |
| GET | `/agents/{id}/context-rules` | Any (an agent: its own) | - |
| PUT | `/agents/{id}/context-rules` | Person; an agent with `manage_contexts` for itself | - |
| GET | `/contexts/{id}` | Any (an agent: its own) | - |
| PATCH | `/contexts/{id}` | Person; an agent with `manage_contexts` for itself | - |
| DELETE | `/contexts/{id}` | Person; an agent with `manage_contexts` for itself | - |
| POST | `/contexts/{id}/reset` | Person; an agent with `manage_contexts` for itself | - |
| POST | `/contexts/{id}/archive` | Person; an agent with `manage_contexts` for itself | - |
| POST | `/contexts/{id}/approve-instructions` | Person | - |

### Runs and usage

[Runs](#runs)

| Method | Path | Who | Extension |
|---|---|---|---|
| POST | `/agents/{id}/runs` | Person | - |
| POST | `/projects/{key}/issues/{number}/chats` | Person | - |
| GET | `/chats/{id}` | Person (their own) | - |
| POST | `/chats/{id}/messages` | Person (their own) | - |
| GET | `/notifications` | Any (their own) | - |
| POST | `/notifications/read` | Any (their own) | - |
| GET | `/runs` | Any (an agent: its projects) | runs.read |
| GET | `/runs/{id}` | Any (an agent gets less) | runs.read |
| POST | `/runs/{id}/cancel` | Person | - |
| POST | `/runs/{id}/override-hold` | Person | - |
| POST | `/runs/{id}/start-now` | Person | - |
| GET | `/runs/{id}/blocks` | Any | - |
| GET | `/runs/{id}/transcript` | Person | - |
| GET | `/runs/{id}/transcript.txt` | Person | - |
| GET | `/queue` | Any | - |
| GET | `/usage` | Any | - |
| GET | `/dashboard` | Any | - |
| GET | `/admin/housekeeping` | Owner | - |
| POST | `/admin/housekeeping/copies/{run}/remove` | Owner | - |

### Inbox

[Inbox](#inbox)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/inbox` | Any (an agent: its projects) | - |

### Extensions

[Extensions](#extensions)

| Method | Path | Who | Extension |
|---|---|---|---|
| POST | `/extensions` | Owner | - |
| GET | `/extensions` | Person | - |
| GET | `/extensions/permissions` | Any | - |
| GET | `/extensions/{id}` | Person | - |
| PUT | `/extensions/{id}` | Owner | - |
| DELETE | `/extensions/{id}` | Owner | - |
| POST | `/extensions/{id}/enable` | Owner | - |
| POST | `/extensions/{id}/disable` | Owner | - |
| POST | `/extensions/{id}/rotate-key` | Owner | - |
| GET | `/extensions/self` | An extension's own key | always allowed |
| GET | `/extensions/self/events` | An extension's own key | events.read |
| POST | `/extensions/self/ack` | An extension's own key | events.read |

### Automations, webhooks and dashboards

[Automations](#automations), [Agent workflows](#agent-workflows),
[Webhooks](#webhooks), [Dashboards](#dashboards)

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/projects/{key}/automations` | Any | automations.manage |
| POST | `/projects/{key}/automations` | Person; an agent with `manage_automations` | automations.manage |
| POST | `/projects/{key}/automations/test` | Person; an agent with `manage_automations` | automations.manage |
| GET | `/projects/{key}/automations/{id}` | Any | automations.manage |
| PATCH | `/projects/{key}/automations/{id}` | Person; an agent with `manage_automations` | automations.manage |
| DELETE | `/projects/{key}/automations/{id}` | Person; an agent with `manage_automations` | automations.manage |
| POST | `/projects/{key}/automations/{id}/enable` | Person; an agent with `manage_automations` | automations.manage |
| POST | `/projects/{key}/automations/{id}/disable` | Person; an agent with `manage_automations` | automations.manage |
| GET | `/projects/{key}/automation-firings` | Any | automations.manage |
| GET | `/projects/{key}/workflows` | Person; an agent with `manage_workflows` | workflows.manage |
| POST | `/projects/{key}/workflows` | Person; an agent with `manage_workflows` | workflows.manage |
| POST | `/projects/{key}/workflows/validate` | Person; an agent with `manage_workflows` | workflows.manage |
| POST | `/projects/{key}/workflow-dry-run` | Person; an agent with `manage_workflows` | workflows.manage |
| GET | `/projects/{key}/workflows/{name}` | Person; an agent with `manage_workflows` | workflows.manage |
| GET | `/projects/{key}/workflows/{name}/activity` | Person; an agent with `manage_workflows` | workflows.manage |
| GET | `/projects/{key}/workflows/{name}/template` | Person; an agent with `manage_workflows` | workflows.manage |
| POST | `/projects/{key}/workflow-templates/import` | Person; an agent with `manage_workflows`. Registering an agent in it: owner | workflows.manage |
| PUT | `/projects/{key}/workflows/{name}` | Person; an agent with `manage_workflows`, while off | workflows.manage |
| DELETE | `/projects/{key}/workflows/{name}` | Person; an agent with `manage_workflows`, while off | workflows.manage |
| POST | `/projects/{key}/workflows/{name}/enable` | Person | - |
| POST | `/projects/{key}/workflows/{name}/disable` | Person; an agent with `manage_workflows` | workflows.manage |
| POST | `/projects/{key}/workflows/{name}/pause` | Person; an agent with `manage_workflows` | - |
| POST | `/projects/{key}/workflows/{name}/resume` | Person; an agent with `manage_workflows` | - |
| POST | `/projects/{key}/workflows/{name}/plan/accept` | Person | - |
| POST | `/projects/{key}/workflows/firings/{id}/confirm` | Person | - |
| POST | `/projects/{key}/workflows/firings/{id}/reject` | Person | - |
| POST | `/projects/{key}/workflows/firings/{id}/dismiss` | Person | - |
| GET | `/projects/{key}/webhooks` | Person (agents: `403`) | webhooks.manage |
| POST | `/projects/{key}/webhooks` | Owner | webhooks.manage |
| GET | `/projects/{key}/webhooks/{id}` | Person | webhooks.manage |
| PATCH | `/projects/{key}/webhooks/{id}` | Owner | webhooks.manage |
| DELETE | `/projects/{key}/webhooks/{id}` | Owner | webhooks.manage |
| POST | `/projects/{key}/webhooks/{id}/enable` | Owner | webhooks.manage |
| POST | `/projects/{key}/webhooks/{id}/disable` | Owner | webhooks.manage |
| POST | `/projects/{key}/webhooks/{id}/rotate-secret` | Owner | webhooks.manage |
| POST | `/projects/{key}/webhooks/{id}/ping` | Owner | webhooks.manage |
| GET | `/projects/{key}/webhooks/{id}/deliveries` | Person | webhooks.manage |
| GET | `/projects/{key}/webhooks/{id}/deliveries/{delivery}` | Person | webhooks.manage |
| POST | `/projects/{key}/webhooks/{id}/deliveries/{delivery}/redeliver` | Owner | webhooks.manage |
| GET | `/dashboards` | Any | dashboards.manage |
| POST | `/dashboards` | Person (agents: `403`) | dashboards.manage |
| POST | `/dashboards/validate` | Writer | dashboards.manage |
| GET | `/dashboards/{name}` | Any | dashboards.manage |
| PUT | `/dashboards/{name}` | Person (agents: `403`) | dashboards.manage |
| DELETE | `/dashboards/{name}` | Person (agents: `403`) | dashboards.manage |
| GET | `/dashboards/{name}/data` | Any | dashboards.manage |

### Search, events and consumers

[Search](#search), [Events and consumers](#events-and-consumers)

An agent registered for some projects gets `403` on the consumers routes and
sees only its projects' events.

| Method | Path | Who | Extension |
|---|---|---|---|
| GET | `/search` | Any | - |
| GET | `/events` | Any | - |
| GET | `/consumers` | Any (not a registered agent) | - |
| PUT | `/consumers/{name}` | Writer (not a registered agent) | - |
| DELETE | `/consumers/{name}` | Writer (not a registered agent) | - |
| GET | `/consumers/{name}/events` | Any (not a registered agent) | - |
| POST | `/consumers/{name}/ack` | Writer (not a registered agent) | - |

Which of these a given kind of key may call was probed on a running server with
an owner key, a registered agent's key, an extension's key, a `read` key and no
key; the table follows the answers (`403` where the key is refused) and the rules
stated in the sections below.

## Index

### `GET /api/v1`

The route table: `{"name", "version", "docs", "mcp", "endpoints": [{"method",
"path", "public"}]}`; paths are relative to `/api/v1`.

## Authentication endpoints

### `POST /api/v1/setup`

First run only, no credentials. Body `{"name", "password"}` (password at
least 10 characters). `201` with the owner user `{id, name, kind, role,
disabled}`. `409` once an owner exists.

### `POST /api/v1/auth/sign-in`

No credentials. Body `{"name", "password"}`. `200` with the user and a
`Set-Cookie: aurora_session=...`. `401` `"invalid name or password"`; `429`
with `Retry-After` while the name or the address is locked after repeated
failures (the password is not even checked then).

### `POST /api/v1/auth/sign-out`

Ends the cookie session if there is one and clears the cookie. `204`.

### `GET /api/v1/auth/me`

`{"user": {...}, "scope": "read"|"write", "via": "key"|"session", "agent":
null | {"id", "enabled", "projects"}}`. `agent` is set for a registered agent
user; this is the one call a disabled agent may make.

## Keys and users

### `GET /api/v1/keys`

Query `user_id` (default: you; other users only for the owner). Array of keys
`{id, user_id, name, prefix, scope, created, last_used, revoked}`; never the
secret. `403` for another user's keys.

### `POST /api/v1/keys`

Body `{"name", "scope"?: "read"|"write", "user_id"?}` (`user_id` other than
your own: owner only). `201` with the key plus its one-time `"key"` secret.
`409` for a disabled user.

### `DELETE /api/v1/keys/{id}`

Revokes the key (idempotent). `204`. `404`, `403` for another user's key.

### `POST /api/v1/keys/{id}/rotate`

Replaces the secret of a live key in place; the old secret stops working.
`200` with the key and the new `"key"`. `409` for a revoked key.

### `GET /api/v1/users`

Owner only (`403` otherwise). Array of users, by id. A user of kind `team` is a
human team (see "Teams and assignment" in [agents.md](agents.md)): cards are
assigned to it, and nobody signs in as it.

### `POST /api/v1/users`

Owner only. Body `{"name"}`. Creates an agent user (no password; it acts
through its keys). `201` with the user. `409` if the name is taken.

## Workers

A worker is another machine that runs agents for this server, through the
`aurora-worker` program. The owner makes a pairing code; the program sends it
back once and receives a key of its own. A worker key is accepted only on the
routes under `/api/v1/worker/`; everywhere else, MCP and the pages included, it
gets `403`.

### `GET /api/v1/workers`

Owner only. Array of workers `{id, name, user_id, key_prefix, version,
paired_by, created, revoked, last_seen, last_address}`, revoked ones included.

### `POST /api/v1/workers/pairing-codes`

Owner only. `201` with `{"code": "ABCD-EFGH", "expires"}`: the code is shown
once (only its hash is kept), is valid for 10 minutes and pairs one worker. On
the worker: `aurora-worker pair <server address> <code>`. A replay with the
same request id answers `"code": null`.

### `POST /api/v1/workers/{id}/revoke`

Owner only. The worker's key stops working at once and its name is free for a
new pairing; writes `worker.revoked`. Revoking a revoked worker changes nothing.
`204`. `404` for an unknown worker.

### `POST /api/v1/worker/pair`

Public. Body `{"code", "name", "version"?}`: the pairing code, the machine
name and the worker program's version. In one transaction the code is used,
the worker, its user and its key are created and `worker.paired` is written.
`201` with `{"worker", "key", "settings"}`; `"key"` is shown this once. `401`
for a code that is unknown, used or expired (one answer for all three); `409`
when a worker that is not revoked already has the name. Wrong codes count like
failed sign-ins of the calling address (5 in 15 minutes, then `429`). The
`Idempotency-Key` header is honoured: a repeat answers the same body with
`"key": null`; pair again with a new code if the first answer was lost.

## Remote runs

A run of an agent placed on a worker (`"placement": "worker"`) is never started
by this server's runner: it stays `queued` until a worker claims it. These
routes take a worker key and nothing else (any other key, the owner's
included, gets `403`); a worker reports only on runs it holds, under the lease
it was given. Every write takes a request id and is safe to repeat.

A lease lasts the worker's `lease_secs` setting (default 300 s) and is renewed
by every poll that lists the run. When it runs out, the server ends the run:
`interrupted` with the error `worker lost` (a comment on the card, which moves
back, as after a server crash), or `canceled` when a person had asked it to
stop. Nothing is restarted by itself. A server that restarts leaves leased runs
alone and gives each at least a full lease from its start, so a worker that
could not reach it meanwhile can report.

### `POST /api/v1/worker/poll`

The heartbeat. Body `{"runs": [{"run_id", "lease_id"}], "tools"?: [{"name",
"version", "path", "status": "ok|missing|broken", "signed_in":
"yes|no|unknown"}], "wait_secs"?: n}`. `runs` lists the runs the worker holds;
`tools`, when present, replaces what the worker reported of its tools. The
answer: `{"settings": {"version", "settings", ...}, "renewed": [run id],
"lease_until", "abandon": [run id], "cancel": [run id], "free_slots", "offer":
null | spec, "notice"?}`. Each listed run still held under its lease has its
lease renewed until `lease_until`; `abandon` lists the runs the worker must stop
and report nothing more on (ended, lease lost or held by nobody); `cancel` the
runs a person asked to stop (stop them and report the end with `finish`).

`offer` is a claimed run: the oldest queued run this worker may take (it
accepts the agent and the project, has the agent's tool, and has a free slot
overall and for the tool; the agent's `max_concurrent`, contexts and area holds
apply), already `starting` under a new lease, with its spec `{run_id,
lease_id, lease_until, key, issue, project, reason, agent_id, agent, tool,
command, args, extra_args, work_dir, message, context_id, branch, base_branch,
clone_url, timeout_seconds, max_run_seconds, server_url, thread_folder,
changes_since, gone}`. `key` is the run's
own key, shown once and revoked when the run ends; `extra_args` are the tool's
arguments for a saved session: resume it, or fork the team's base; MCP is at
`<server_url>/mcp`. The program starts in the run's working copy. Only for a run
without one are `context_id` and, for a thread forked from the base,
`thread_folder` set: they name the folder it starts in (`contexts/<id>`, or one
under the worker's `base-folders`). `changes_since` is the commit the session
knows the code at: for the run that forks, the one the base was made at; for a
run that resumes a thread, the one it saw last. `gone` is the text the program prints
when the session to continue does not exist.

A run gets a working copy when the agent has no fixed `work_dir` and the project
has a clone address: the worker's own override for the project
(`clone_urls` in its settings) or else the project's `repo_url`. Then
`clone_url` is that address, `branch` the run's new branch
(`aurora/<KEY>-<n>-run<id>`) and `base_branch` the branch to start from
(`null`: the repository's default). The worker keeps its own clone under its
working folder (`repos/<KEY>`), fetches it, and makes the worktree
`worktrees/<run id>` on that branch. The spec never carries a git credential:
the worker's git uses the credentials of the account it runs as, and nothing
pushes the branch. Without a clone address `clone_url` and `branch` are `null`.
A
server without a public URL (`--public-url`) claims nothing and says so in
`notice`. A paused or full worker is offered nothing.

With `wait_secs` (at most 25) and a free slot, the answer is held while there
is nothing to say (no offer, nothing to abandon or cancel), and sent as soon
as there is, when the time is up, or when the server shuts down. A repeat with
the same request id answers the same body, except that the offer is only
`{"run_id", "lease_id", "lease_until", "replayed": true, "note"}`: the spec and
its key are shown once. `403` for any key but a worker's, `409` for a revoked
worker.

A worker that says `"removes_folders": true` is told in `remove_contexts` of the
context ids whose thread was removed (see `PUT /settings/threads`) and ran on
it: it removes `contexts/<id>` in its working folder and lists those in
`removed_contexts` of a later poll. An id is named in every answer until then,
so a worker that was offline, or lost an answer, still hears of it, and no id is
ever given to another context. `kept_contexts` lists those it could not remove
yet; they are not named while it says so.

### `POST /api/v1/worker/runs/{id}/started`

Body `{"lease_id", "pid", "worktree"?: {"path", "base_ref", "base_commit"},
"changes"?, "fresh"?}`. `changes` is the worker's text on the code since
`changes_since`; it is added to the run's message. A worker whose program said
the session is gone sends `fresh: true` when it starts the program again; the
answer then also has `restart`: `{"message", "extra_args", "thread_folder",
"changes_since", "gone"}` to start it with.
The worker started the run's process: `starting` becomes `running`
(`run.started`), the lease is renewed and the run's context, if any, is tied to
this worker. `worktree` is the working copy it made for a run whose spec asked
for one: the folder on the worker's machine (one line, at most 1000
characters), the branch it started from and that branch's full commit id; they
become the run's `worktree_path`, `base_ref` and `base_commit` (shown to people,
never to agents). It is ignored for a run without a working copy. `200` with `{"run": {"id", "status", "outcome",
"error", "lease_until", "cancel_requested"}, "changed"}`; a repeat answers
`"changed": false`. `409` when the worker does not hold the run under that
lease, when the run has ended, or when its lease already ran out (the worker
must stop the process); `404` for an unknown run.

### `POST /api/v1/worker/runs/{id}/finish`

Body `{"lease_id", "end":
"exited|timed_out|canceled|not_started|working_copy_failed", "exit_code"?,
"error"?, "worktree"?, "changes"?}` (`changes`, as on `started`, after a
restart). The run ends as the local runner would end it:
`exited` with code 0 `succeeded`, any other code `failed`; `timed_out`,
`not_started` and `working_copy_failed` `failed`; `canceled` `canceled` (with
the person who asked as the actor). `working_copy_failed` says the worker could
not make the working copy (a clone or fetch failed, the base branch is
missing); the run's error is "the worker could not make the working copy: "
and the worker's `error`.

`worktree` is what the worker found in the working copy after the process
ended, by the same rules as a local run (removed only when it has no changes):
`{"state": "none|removed|kept", "has_changes"?, "changed_files"?, "ahead"?,
"note"?, "files"?, "files_cut"?, "evidence"?}`, with `evidence` shaped like a
run's `outcome_detail.repo`. It is recorded once, for a run whose working copy
is still open; without it a run with a working copy is recorded `kept` and "not
inspected" (`none` after `working_copy_failed`). The run page's "Next step for
a person" then names the worker and the folder on its machine. The run's key is revoked in the same transaction (`run.finished`).
`200` with `{"run", "changed"}`. A run that already ended (a repeat, or its
lease ran out first) answers `"changed": false` with the run as it is: an ended
run is never taken back. `409` for a run of another worker, or one active under
another lease; `404` for an unknown run. When the run streamed output, its
transcript is closed with exactly the output the server recorded, and its size
is the run's `transcript_bytes`.

When the server itself asked for the stop (see `output` below), the run ends
`canceled` with no person as the actor and an error that names the limit; a
cost stop is recorded as a budget stop, as for a local run.

### `POST /api/v1/worker/runs/{id}/output`

Body `{"lease_id", "offset", "stream": "o|e", "data"}`. A batch of the run's
output: `data` is text (the worker sends whole characters), `stream` says
whether it came from standard output or standard error, and `offset` is where
`data` starts in the worker's output, counted in UTF-8 bytes from 0 across
both streams. The server appends it to the run's transcript, so the live
Output panel shows it at once. Only a `running` run takes output.

Batches are placed by their offset. A batch that the server already has is
accepted and nothing is written again. A batch that overlaps has the part the
server already has skipped. A batch that starts past what the server has is
refused with `409` `{"error", "expected_offset"}`; resend from that offset.
`200` with `{"offset", "accepted", "cancel_requested"}`: `offset` is where the
next batch starts and `accepted` how many bytes of this one were new.

The server reads the reported cost from standard output. When it passes the
agent's `max_cost_micros`, or the output passes the transcript size cap
(`AURORA_TRANSCRIPT_MAX_BYTES`, 8 MiB by default), the server asks the worker
to stop the run. The worker learns this from `cancel_requested` here and from
`cancel` in its next poll. A batch is at most 1 MiB (`422` otherwise). The
answer is `409` when the worker does not hold the run under that lease, when
the run has not started or has ended, and for a revoked worker.

### Builds of team bases

A team placed on a worker has its base built there (see Teams), and the build
goes like a run. A poll that says `"builds_bases": true` may be handed one, in
`build` (at most one of `offer` and `build` per answer), and lists those it
holds in `"builds": [{"build_id", "lease_id"}]`; a worker that does not say so
is given none. A build takes one of the worker's slots. The answer's
`cancel_builds` are builds the server ended (a person canceled, or the cost
passed the team's limit): stop them and report the end, which records what they
cost. `abandon_builds` are no longer held: stop them and report nothing. A lease
that runs out, and a revoked worker, end the build `interrupted`.

`build` is `{build_id, lease_id, lease_until, project, tool, command, args,
mcp, message, where_note, folder, clone_url, base_branch, timeout_seconds,
max_run_seconds, server_url}`. The worker fetches its clone, checks out the
current commit of `base_branch`, runs the program in the folder `folder` (kept,
so the session stays) on `message` followed by `where_note` with `{commit}` and
`{checkout}` filled in, and removes the checkout before reporting the end. No
key is given. A repeated request answers `build` as `{build_id, lease_id,
lease_until, replayed, note}`.

### `POST /api/v1/worker/builds/{id}/started`

Body `{"lease_id", "commit", "folder"}`: the program started on a checkout of
`commit`, and its session is in `folder` on the worker. `200` `{"running"}`.

### `POST /api/v1/worker/builds/{id}/finish`

Body `{"lease_id", "end", "exit_code"?, "error"?}` with `end` as for a run. The
server reads the session id, the map, the size and the cost from the output, and
stores the base as waiting, or fails the build and says why. `200`
`{"changed"}`; `changed` is `false` for a build the server had already ended.

### `POST /api/v1/worker/builds/{id}/output`

Body as for the output of a run, placed by the same rules; `200` `{"offset"}`.

## Projects

A project is `{id, key, name, created, rules}`. `rules` is the project's own
rules text for agents (empty when there is none; see Prompt templates).

Owners and members also see `repo_path`, `base_branch` and `repo_url` (each
`null` until set): the git repository the project's runs take their working
copies from (see Runs), and the address remote workers clone it from (see
Remote runs). A registered agent's key never gets these fields, and no MCP
tool returns them: the repository's folder is not for agents.

### `GET /api/v1/projects`

Array of projects.

### `POST /api/v1/projects`

Body `{"key", "name", "columns"?: [{"name", "state_type"}]}`. Without
`columns` the project gets Backlog, Todo, In Progress, Done and Canceled. A
state type is `backlog`, `unstarted`, `started`, `completed` or `canceled`.
`201` with the project and its `columns`. `409` for a duplicate key, `422`
for an invalid key or name.

### `GET /api/v1/projects/{key}`

The project.

### `PATCH /api/v1/projects/{key}`

Body: `name`, `rules`, `repo_path`, `base_branch` and/or `repo_url`; only the fields
present change, and at least one is required (`422` otherwise). `rules` is free
text of at most 10000 characters that the default prompt template shows to
agents under "Project rules"; `null` or blank clears it. A request that changes
nothing writes no event. The key cannot be changed. `200` with the project,
`404`, `422`. The `project.updated` event carries the new name, and for the
rules only `{"rules": {"changed": true, "chars": n}}`, never the text.

`repo_path` and `base_branch` are an exception to "anyone who may write": only
the **owner** may set them (`403` for a member or an agent's key), because they
decide which folder of this machine runs work in.

- `repo_path` is an absolute folder (at most 1000 characters). The server runs
  `git` on it before saving: the folder must exist and be inside a non-bare git
  repository with at least one commit. What is stored is the repository's
  top-level folder, so a subfolder is accepted and normalised. `null` or blank
  clears it, and runs go back to getting an empty folder of their own.
- `base_branch` (at most 200 characters) is the branch new working copies start
  from. It must exist in the repository (a local branch, or `origin/<name>`), and
  a repository must be set first (for a project with only a `repo_url` it is
  not checked here; a worker whose clone lacks it fails the run's working copy
  and says why). `null` or blank means "the repository's
  default": `origin/HEAD`, else the branch that is checked out, else `main`, else
  `master`.
- `repo_url` (at most 1000 characters, one line) is the address a remote
  worker clones the repository from, as `git clone` takes it (a URL, `git@host:path`
  or a folder on the worker's machine); a worker may override it per project.
  It is not checked against git here. An address with a credential in it
  (`https://user:password@host/...`, or a `token=`/`password=` style query) is
  refused with `422`: the worker uses the git credentials of the account it runs
  as. `null` or blank clears it, and runs on workers get no working copy.
- `422` says what is wrong in words, for example "git was not found on PATH" when
  `git` is not installed.
- The event carries only `{"repo_path": {"changed": true, "set": true|false}}`
  (and the same for `base_branch` and `repo_url`), never the folder, the branch
  name or the address.

### `GET /api/v1/projects/{key}/completion-policy`

The project's completion policy (see "Completion policy" below):
`{"require_blockers_done", "require_check", "check_command", "check_dir",
"check_timeout_seconds"}`. A project that never set one has both rules `false`,
no command or folder and a timeout of 600. An agent's key gets the two rules and
the timeout only, never the command or the folder.

### `PATCH /api/v1/projects/{key}/completion-policy`

Owner only (`403` otherwise). Only the fields present change; at least one is
required.

- `require_blockers_done` (bool): an agent may move a card into a completed
  column only when every issue that blocks it is in a completed column
  (archived blockers are ignored; a canceled blocker is not done).
- `require_artifacts_approved` (bool, off by default): an agent may do so only
  when the newest revision of every artifact of the card is approved; the
  refusal names the artifacts and their state. The policy also lists it in
  the answer of `GET`.
- `require_check` (bool): an agent may do so only when the project's check
  passes. It needs a `check_command` (`422` otherwise). The check runs on a
  copy of the card's newest commit, not on the folder's current contents; see
  [agents.md](agents.md#completion-policy-and-confirmation).
- `check_command`: the program followed by its arguments, an array of 1-64
  strings, never a shell string. `null` clears it (only while `require_check`
  is off).
- `check_dir`: the folder the command runs in; `null` or blank means the
  server's own folder. For a card with work in the project's repository it is
  the matching folder of the copy (blank: its top) and must lie inside the
  repository.
- `check_timeout_seconds`: 1-3600, default 600.

`200` with the policy, `403`, `404`, `422`. A request that changes nothing
writes no event. The `completion_policy.updated` event says which rules are on
and that the command or folder *changed*, never what they are.

### Test definitions

A test definition is a named command of a project that validates work, run by
[validation runs](#validation-runs); [validation.md](validation.md) explains how
the parts fit. Only the owner creates, changes and removes them, because a
definition is a command the server runs. Everyone who can read the project,
agents included, reads them in full.

**Environment values are not secrets.** They are stored as they are and shown
to everyone who can read the project, so do not put passwords, tokens or keys
in `env`.

- `name`: 1-100 characters, unique in the project (ASCII case is ignored).
- `command`: the program followed by its arguments, 1-64 strings, never a shell
  string.
- `dir`: the working folder, relative to the repository; empty (the default) is
  its root. A root, a drive, `..` and names ending in a dot or space are
  refused.
- `env`: up to 64 variables, as an object of name to string.
- `timeout_seconds`: 1-21600, default 600.
- `cost_class`: `cheap`, `normal` (default) or `expensive`.
- `areas`: the code it covers, as issues declare areas: paths and `@names`
  (once any context makes a name, a name must be one of them).
- `evidence`: what decides that it passed; only `exit_code` (the default, 0
  passes).

A project has at most 200 definitions. The events `test_definition.created`,
`test_definition.updated` (with the names of the `changed` fields) and
`test_definition.deleted` carry the name and never the command or the
environment.

### `GET /api/v1/projects/{key}/test-definitions`

`{"test_definitions": [...]}`, by name.

### `POST /api/v1/projects/{key}/test-definitions`

Owner only. Takes `name`, `command` and any of the other fields; `201` with the
definition, `403`, `404`, `409` (the name is taken), `422`.

### `GET /api/v1/projects/{key}/test-definitions/{id}`

One definition, or `404`.

### `PATCH /api/v1/projects/{key}/test-definitions/{id}`

Owner only. Changes the fields present (`env` and `areas` are replaced whole);
`200` with the definition, `403`, `404`, `409`, `422`. A request that changes
nothing writes no event.

### `DELETE /api/v1/projects/{key}/test-definitions/{id}`

Owner only. `200` with what was removed, `403`, `404`, `409` (a
[workflow](workflows.md#running-a-test) names it).

### Validation policy

Which test definitions run at which trigger. It is read-only: Aurora works it
out from the [workflows that require tests](workflows.md#requiring-tests) and
are on, and queues [validation runs](#validation-runs) at the triggers. To
change it, change those workflows. Everyone who can read the project reads it.

It is given as rules `{"trigger", "mode", "definitions", "postpone_to"}`:

- `trigger`: `revision` (a new change revision touching an area),
  `task_completion`, `initiative_completion` or `manual`.
- `definitions`: names of test definitions.
- `mode`: `add` (default) keeps what broader levels give for the trigger;
  `replace` drops it. A `replace` rule with no definitions switches the trigger
  off.
- `postpone_to`: the definitions do not run at `trigger` but at this later one
  (`revision`, then `task_completion`, then `initiative_completion`; `manual`
  takes no part).

The levels are the project, then areas (paths and `@names`), then the task.
When in doubt a check runs:

- A task with several areas gets the union over them, and an area without rules
  keeps the project's.
- An area rule replaces only where its area contains the task's whole area;
  where they merely overlap it adds. A task with no areas gets the project's
  rules.
- Among area rules, running a definition wins over postponing it.
- A postponed definition runs at the later trigger even if a rule replaces that
  trigger's list.

### `GET /api/v1/projects/{key}/validation-policy`

`{"project": [rules], "areas": [{"area", "rules"}]}`.

### `GET /api/v1/projects/{key}/issues/{number}/validation-policy`

`{"rules", "effective": {"areas", "triggers"}}`: what is required of this task
alone, and what applies to it. Each of the four triggers has `run`, a list of
`{"definition", "from", "postponed_from"}`, and `postponed`, a list of
`{"definition", "to", "from"}`. `from` is `{"level", "area", "workflow"}`:
`project`, `area` or `task`, the area if any, and the name of the workflow that
asks for it.

### Validation runs

A validation run executes one test definition against one revision of a task's
change, with no agent or AI involved. The owner starts runs by hand, and
[workflows](workflows.md#requiring-tests) queue them at the triggers of the
[validation policy](#validation-policy):

- `revision`: a new change revision, tested against the areas of the files it
  changed (the task's declared areas when none are recorded).
- `task_completion`: the task enters a completed column; its newest revision.
- `initiative_completion`: one batch tests the newest integration result among
  the completed tasks and lists in `covered` the tasks integrated into that
  branch up to then. Their work is in that commit; none is thereby proven by
  itself. A completed task whose newest revision was not integrated is tested on
  its own revision.
- `manual`: only on request, see below.

A trigger queues one run per definition, revision, tested commit and trigger,
however often its event is delivered. A project without a workflow that
requires tests, or without a repository, queues nothing, and history from before the server first ran this is not
replayed. When 200 runs already wait, the run is not queued and the task gets a
`validation_run.skipped` event. A failed run is one item in the
[inbox](inbox.md) until a later run of the definition on the task passes.

The server makes a throwaway copy of the revision from the project's repository
(under `validation/` in the data folder), runs the command in the definition's
folder with the definition's variables over the server's environment (without
its `AURORA_` settings), and deletes the copy. The command and whatever it
starts are killed together at the time limit and at shutdown. It runs as the
server's user and is not a sandbox: the revision's code runs with that user's
rights. At most two runs execute at once and one per project; the rest wait, at
most 200 per project.

- `state`: `queued`, `running`, `passed` (exit code 0), `failed` (any other
  end of the command) or `inconclusive` (no verdict: the time limit, a command,
  folder or revision that is not there, a server that stopped). A run still
  `running` after a restart becomes `inconclusive`; a queued one still runs.
- `definition`: the whole definition as it was when the run was queued.
- `revision_id`, `revision`, `number`: what was tested and its task.
- `trigger` (absent for a run started by hand; `workflow` for a workflow's
  [test block](workflows.md#running-a-test), which no rule can name) and
  `covered` (task numbers, only for an initiative's completion).
- `created`, `started`, `finished`, `duration_ms`, `exit_code`, `note` (why a
  run is inconclusive).
- `output`: the last 64 KiB of both pipes; `output_cut` when more was printed.

A revision that only a worker machine holds cannot be copied, so its run is
`inconclusive`. Events `validation_run.queued`, `validation_run.started` and
`validation_run.finished` carry no command or output.

### `GET /api/v1/projects/{key}/validation-runs`

`{"validation_runs": [...]}`, the newest 100 without `output`; `?number=` keeps
one task's, including batches that cover it.

### `POST /api/v1/projects/{key}/issues/{number}/validation-runs`

Owner only. Queues what the task's policy lists under `manual` for its newest
revision; `201` with `{"validation_runs": [...]}`, runs queued before included.
`403`, `404`, `422` (no repository, no revision, or too many runs wait).

### `POST /api/v1/projects/{key}/validation-runs`

Owner only. `{"definition_id", "revision_id"}`; `201` with the queued run,
`403`, `404`, `422` (the project has no repository, or too many runs wait).
Send a request id to make a repeat safe.

### `GET /api/v1/projects/{key}/validation-runs/{id}`

One run with its output, or `404`.

### Validation on a task

A task's read (`GET .../issues/{number}` and the MCP tool `get_issue`) has
`validation`, apart from its column: `{"state", "revision_id", "revision",
"checks": [{"definition", "state", "run_id"}], "failed", "stale_pass",
"required_before_integration", "overridden"}`. It is about the newest revision
of the task's change (`revision`; `null` without one, and the state is then
`not_required`).

The required checks are what the [policy](#validation-policy) makes due for that
revision at `revision` and `task_completion`; checks left to
`initiative_completion` or `manual` are not required of a task. For each, the
newest run on that revision counts. `state` is `not_required` (nothing due),
else the worst of the checks: `failed`, `inconclusive`, `pending` (queued,
running or not run), else `passed`. `failed` names the definitions that failed.
A newer revision makes an older pass stale: `stale_pass` is then the earlier
revision that passed a required check.

### `GET /api/v1/projects/{key}/validation-requirement`

`{"required": bool}`: "validation required before integration". Off by default.

### `PUT /api/v1/projects/{key}/validation-requirement`

Owner only (`403` otherwise). Body `{"required": bool}`; `200` with
`{"required"}`. While on, integration is blocked unless the state is `passed` or
`not_required` (gate `validation_required`). A `task_completion` check runs when
the card is completed; the owner can also start a run by definition and
revision. A change writes `project.updated` `{require_validation}`. It takes a
request id.

### `POST /api/v1/projects/{key}/issues/{number}/change/validation-override`

Owner only (`403` otherwise). Body `{"reason": "..."}` (1 to 500 characters).
Lets the newest revision be integrated although its checks have not passed;
`{"overridden": true}`, or `false` when it was overridden already. `409` when
the change is no longer worked on or nothing blocks it, `422` for a missing or
long reason. Records `gate.overridden` on the task's card with the person and
the reason. A newer revision needs its own. It takes a request id.

### `GET /api/v1/projects/{key}/intake`

The intake gate of the project (see "Intake gate" below): `{"enabled",
"wanted_column_id", "route_people", "route_agents", "triage_agent_id",
"checks", "type_checks", "stuck_after_minutes"}`. A project that never set it has
the gate off.

### `PATCH /api/v1/projects/{key}/intake`

Owner only (`403` otherwise). Only the fields present change.

- `enabled` (bool): turns the gate on or off.
- `wanted_column_id`: a column of the `backlog` kind where new cards wait.
  Turning the gate on while none is set creates a column named `Wanted` first
  on the board (`409` if that name is taken: give the id instead).
- `route_people` (default `true`), `route_agents` (default `false`): whose new
  cards land in the wanted column, whatever column the request names.
- `triage_agent_id`: the user id of the agent that may move cards out of the
  wanted column; `null` clears it.
- `checks`: the checks of every issue type without a list of its own.
- `type_checks`: lists by issue type id; `null` removes a type's list.
- `stuck_after_minutes` (default 1440, at most 525600): how long a card may wait
  in the wanted column before people are [told](#cards-that-wait-too-long); `0`
  tells nobody.
- `review_removals` (default `false`): turns on the [removal gate](#removal-gate),
  with or without `enabled`.

`200` with the settings, `403`, `404`, `422`. A change writes `intake.updated`.

### `GET /api/v1/projects/{key}/integration`

`{"allowed": bool}`: whether the project allows integrating a task's change
into its base branch (see `POST .../change/integrate`). Off by default.

### `PUT /api/v1/projects/{key}/integration`

Owner only (`403` otherwise). Body `{"allowed": bool}`; `200` with
`{"allowed"}`. A change writes `project.updated` `{allow_integration}`; the
same value again writes nothing. It takes a request id.

### `GET /api/v1/projects/{key}/review-requirement`

`{"required": bool}`: whether integrating a change needs an approval of its
newest revision. On by default; it matters once integration is allowed. See
`docs/review.md`.

### `PUT /api/v1/projects/{key}/review-requirement`

Owner only (`403` otherwise). Body `{"required": bool}`; `200` with
`{"required"}`. A change writes `project.updated` `{require_review}`; the same
value again writes nothing. It takes a request id.

### `GET /api/v1/projects/{key}/agent-approvals`

`{"counts": bool}`: whether an agent's approval counts towards a revision being
approved for integration. Off by default.

### `PUT /api/v1/projects/{key}/agent-approvals`

Owner only (`403` otherwise). Body `{"counts": bool}`; `200` with `{"counts"}`.
A change writes `project.updated` `{agent_approvals_count}`; the same value
again writes nothing. It takes a request id.

## Removal gate

While `review_removals` is on, archiving a card, or moving it into a `canceled`
column, answers `200` with the card unchanged and records a removal request. The
card then carries `removal` until a person decides. A canceled card can be
archived without a request.

One removal needs no review: whoever created a card may cancel or archive it
while it still waits in the wanted column and has no links (blocking or related
cards, parent, subtasks, documents, initiative) and no history (comments, runs,
moves, earlier requests, changes by anybody else). It writes
`issue.removal_withdrawn` with the change.

A request nobody answers stays open and is never carried out by itself. Every 24
hours the server notifies every enabled owner and member (`kind` is
`removal_reminder`) and writes `issue.removal_reminder`.

### `GET /api/v1/projects/{key}/issues/{number}/removal`

`{"request"}`: the newest request about the card, or `null`.

### `POST /api/v1/projects/{key}/issues/{number}/removal`

One step, as the body:

- `{"request": {"reason": "..."}}`: ask for the card to be canceled. On a request
  made by a move or an archive, whoever asked adds the reason this way.
- `{"options": [...]}`: a person or the triage agent replaces the options. Each is
  `{"kind": "cancel_reconnect"}` (dependents wait for the card's blockers
  instead), `{"kind": "cancel_cascade", "with": [numbers]}` (also the listed
  dependents), `{"kind": "merge", "into": number}` (the other card receives its
  comments, links and subtasks and a comment naming its runs, which stay on the
  removed card), `{"kind": "park"}` (move to a backlog column) or
  `{"kind": "keep", "reason": "..."}`. The three removing kinds also take
  `"runs"`: `"wait"` (the default) or `"stop"`, for the runs in flight (queued,
  starting or running) on the cards removed. The answer shows each option's id,
  `plan` and `changes`.
- `{"review": {"options": [...], "recommended": n, "why": "..."}}`: the same,
  and marks the option at place `n` (from 1) as `recommended`, with the reason.
  For a person, or an agent whose active run on the card is of a workflow node
  with the `removal_review` right. An option that does not hold for the card
  refuses the call, here and in `options`; so does a cascade that lists no
  dependent. A review also refuses parking a card that is in that column already.

  Each option of the answer may have `warnings`: a card that stays and still
  waits for a removed one (`drops work ... needs`), one that no card leads to
  afterwards (`without a path to its goal`), a parent losing a subtask (these
  three not for a merge, which hands the work on), and each run in flight on a
  removed card, except the reviewing one. A review that changes the options
  also writes a comment on the card, as the reviewer: the options, the
  recommendation, the warnings, and the cards (up to 100 along the `blocks`
  chains are tried) into which a merge would make a cycle. `why` may not
  mention an agent.
- `{"cannot_assess": {"reason": "..."}}`: whoever may `review` gives the open
  request back to people. It stays open; the card gets a comment with the reason,
  every enabled owner and member a notification, and the event is
  `issue.removal_unassessed`. `409` once options are attached; the reason may not
  mention an agent.
- `{"choose": id}`: a person has the option carried out, in one transaction.
  `409` if the cards changed since the options were attached. With `"stop"` the
  runs are canceled in that transaction and their processes ended after it. With
  `"wait"` and a run in flight, the request stays open with `chosen` set
  (`issue.removal_waiting`), and the server carries it out, as the person who
  chose, within about 30 seconds of the last run ending. Until then the person
  may decline, choose again or replace the options. If it can no longer be
  carried out as shown (a run that comments on a card being merged is enough;
  one that only moves its card is not), the choice is dropped
  (`issue.removal_wait_ended`, and a notification): attach the options again if
  the cards changed, then choose.
- `{"decline": {"reason": "..."}}`: a person closes the request.
- `{"restore": {}}`: a person brings back every card the chosen option removed,
  with the links and parents it changed. Use it on the card the request was
  about; `unarchive` and `move` bring back one card without its links.

`200` with the request, `403`, `404`, `409`, `422`. Repeating a step already done
changes nothing. Events: `issue.removal_requested`, `issue.removal_explained`,
`issue.removal_options`, `issue.removal_decided`, `issue.removal_restored`,
`issue.comments_moved`, the ones named above, plus those of the changes.

## Intake gate

While the gate is on, a card enters a column of the `unstarted` or `started`
kind from any other kind only when it passes the checks of its issue type. This
covers moves and cards created straight into such a column. Moves between those
two kinds are not looked at again. The checks, all on by default:

| Check | The card needs |
|---|---|
| `goal` | a `Goal:` line or a `Goal` heading with text, in the description |
| `done_when` | the same for `Done when` |
| `type` | an issue type |
| `size_label` | a label such as `size-S` |
| `links_reviewed` | its links marked as reviewed since they last changed |
| `no_open_question` | no open question |
| `not_duplicate` | no `duplicates` link from it to another card |
| `plan_place` | a blocking or related link, or a standalone reason |
| `decision_marked` | if titled `Decision: ...`, the `decision` label or type |

Only the triage agent moves a card out of the wanted column; other agents
cannot. A person may park or cancel such a card, but moving it into the working
list counts as skipping triage.

A person may skip the gate by giving `skip_reason` with the move; agents cannot.
A refused move changes nothing, answers `409` with a message naming the failing
checks and `refusal` (`{"refused", "rule": "readiness", "failing",
"untriaged"}`), and is recorded. A refused creation answers `409` and creates
nothing.

While the gate is on, `readiness.status` and a chip on the board and the card
page say where a card stands:

| Status | When |
|---|---|
| `needs_answer` | it has an open question |
| `triaging` | it is in the wanted column and the triage agent has a run going on it, or it is marked as being triaged |
| `waiting` | any other card in the wanted column |
| `ready` | it is outside the wanted column and passes every check |

Finished and canceled cards, and cards outside the wanted column that fail a
check without an open question, have none (`null`). When a person changes the
title or description of a card in the wanted column, its open question and the
being-triaged mark are cleared, so it waits for triage again. The mark also
ends when the card enters or leaves that column.

### Triage again

Once triage has started on a card (a run of a workflow node with the `triage`
right) or decided about it, a person's change of its title or description has it
triaged again:

- in the wanted column, the `issue.updated` event carries `"intake": "edited"`,
  which a workflow link can react to;
- in an `unstarted` column or another `backlog` column, the card moves back to
  the wanted column with that change (`issue.moved` with `"intake": "entered"`);
- a card whose work has started, or a completed or canceled one, stays.

Changes by agents, automations, extensions and imports do not count, and neither
do changes of other fields.

### Cards that wait too long

The server looks every 30 seconds, with or without the workflow engine, for
cards that have been in the wanted column longer than `stuck_after_minutes`. For
each it notifies every enabled owner and member (`kind` is `triage_stuck`), the
card's assignee first, and writes an `issue.triage_stuck` event (`minutes`), once
per stay in the column. For a card that was there before this was recorded, the
stay counts from its creation.

### The original text

The title and description of a card a person creates are kept as `original`
(`{title, description, author_id, created}`) in the issue detail. It is written
once and no later edit changes it; the card's own `title` and `description` are
the refined text. The card page shows both and the changed lines. Cards created
by agents or by an import, and cards older than this feature, have none.

Events, written in the same transaction as what they describe:
`issue.readiness_passed`, `issue.readiness_skipped` (with the reason),
`issue.readiness_refused`, `issue.readiness_marked` and `issue.triaged` (see the
triage call under Issues). `issue.created` and
`issue.moved` carry `"intake": "entered"` or `"left"` when the card crosses the
wanted column.

## Human confirmation

A task whose result is a visual or manual judgment can wait for a person.
Independent of the project's completion policy, a person marks the card as
needing confirmation (`PUT .../confirmation`). From then on:

1. An agent's move of that card into a completed column is **not applied**. The
   agent must send `note` with the move, saying exactly what to look at
   (1-4000 characters); without it the request is `422` and nothing changes.
2. With the note, the card becomes `ready`: the request answers `409` with
   `{"error": ..., "refusal": {"refused": true, "rule": "confirmation",
   "state": "ready_for_confirmation", "note": "..."}}`, and one comment
   (starting with `[Aurora]`, written as the agent, quoting the note) and one
   `issue.ready_for_confirmation` event are added in the same transaction. The
   card stays in its column: Aurora has no separate review column kind, so
   "ready for confirmation" is this state, read with
   `GET .../confirmation`, not a place on the board. A repeated request id gets
   the same answer and no second comment.
3. Only a person can then confirm (`.../confirm`, which moves the card to a
   completed column) or send it back (`.../send-back`, which comments the
   reason and makes it `required` again). A person who moves the card to a
   completed column by hand also confirms it (`issue.moved` carries
   `"policy": {"confirmed": true}`).

If the project's completion policy also requires a build check or blockers
done, those are judged first, so a person is only asked to look at work that
passes them; a refusal for those rules leaves the state as it was. Marking,
removing, confirming and sending back write `issue.confirmation_required`,
`issue.confirmed` and `issue.sent_back` events.

## Completion policy

A project can require evidence before an **agent** moves a card into a column
of the completed kind, by `POST .../move`, by the MCP `move_issue` tool, or by
creating the card there. Both rules are off by default, so a project without a
policy behaves as before. They bind agent users only: a person can always move a
card, and when a rule was on, that move's `issue.moved` event carries
`"policy": {"bypassed": true}`.

Moves that do not enter a completed column from outside one are not affected.

When a rule is not met the move is **not applied**: the card stays where it is,
the request answers `409` and one comment (starting with `[Aurora]`, written as
the agent) and one `issue.completion_refused` event are added in the same
transaction. The answer is
`{"error": "completion refused: ...", "refusal": {...}}`, where `refusal` is
machine-readable:

```json
{"refused": true, "rule": "blockers_done",
 "blockers": [{"identifier": "DEMO-1", "title": "...", "column": "In Progress"}]}

{"refused": true, "rule": "check", "outcome": "failed",
 "exit_code": 3, "detail": null,
 "output_tail": "...the end of the output, at most 16 KiB...",
 "output_truncated": false}
```

`outcome` is `failed` (a non-zero exit, `exit_code` says which; `null` when the
process ended without one), `timed_out` or `not_started` (`detail` says why: the
program was not found, the folder is missing, ...). The blockers rule is judged
first. The `issue.completion_refused` event carries the same facts without the
output, which is in the comment.

The check runs on the server's machine, in the contained way agents' processes
run (killed with its whole process tree at the time limit or at shutdown),
without any `AURORA_*` variable, with no standard input. Its output is the last
16 KiB. Because it is slow it runs outside the database writer; the move is
written afterwards in one short transaction that decides again, so a card that
changed while the check ran is judged as it is then (`409` "the card was moved
while its check ran; repeat the request" if it moved). At most one check runs
per issue (a second move gets `409` "already running") and at most two run at
once on the server; the others wait. A check still running at shutdown is
killed and its request answers `409` "the server is stopping ... repeat the
request"; nothing was written.

A refusal is recorded under the request id like a success (see Idempotency): a
repeat gets the same answer, does not run the check again and does not add a
second comment.

### `GET /api/v1/projects/{key}/columns`

Query `state_type`. Columns `{id, project_id, name, state_type, position}` in
board order.

### `POST /api/v1/projects/{key}/columns`

Body `{"name", "state_type"}`. `201` with the column, added last.

### `PUT /api/v1/projects/{key}/columns/order`

Body `{"ids": [column ids]}` listing every column once. `200` with the columns
in the new order.

### `PATCH /api/v1/projects/{key}/columns/{id}`

Body `{"name"}`. `200` with the column.

### `DELETE /api/v1/projects/{key}/columns/{id}`

`204`. `409` while any issue, archived ones included, is in the column.

### `GET /api/v1/projects/{key}/issue-types`

Array of `{id, project_id, name}`.

### `POST /api/v1/projects/{key}/issue-types`

Body `{"name"}`. `201`.

### `PATCH /api/v1/projects/{key}/issue-types/{id}`

Body `{"name"}`. `200`.

### `DELETE /api/v1/projects/{key}/issue-types/{id}`

`204`. `409` while issues use the type.

### `GET /api/v1/projects/{key}/labels`

Array of `{id, project_id, name, color}`.

### `POST /api/v1/projects/{key}/labels`

Body `{"name", "color"?}` (color `#rrggbb`, default `#808080`). `201`.

### `PATCH /api/v1/projects/{key}/labels/{id}`

Body `{"name"?, "color"?}`, at least one. Applied in one transaction. `200`.

### `DELETE /api/v1/projects/{key}/labels/{id}`

`204`; the label is removed from its issues.

## Issues

An issue is `{id, project_id, number, identifier, type_id, column_id, title,
description, assignee_id, parent, initiative_id, cycle_id, priority, position,
created, updated, archived, labels, blocked, blocker_count}`. `parent` is an
issue number; `cycle_id` is the [cycle](#cycles) that is not closed and holds
the card, or null; `labels` are label ids; `priority` is `urgent`, `high`, `medium`,
`low` or `null`; `blocked` is true while an open blocker exists.

### `GET /api/v1/projects/{key}/issues`

Query (all optional): `column_id`, `state_type`, `label_id`, `assignee_id`,
`parent` (an issue number, or `none` for top-level issues), `include_archived`,
`archived_only`, `limit` (default 50, max 200), `offset`. Response
`{"issues": [...], "total", "limit", "offset"}`, ordered by column position
then issue position.

### `POST /api/v1/projects/{key}/issues`

Body `{"title", "description"?, "type_id"?, "column_id"?, "assignee_id"?,
"assignee"?, "parent"?, "initiative"?, "priority"?, "labels"?: [label ids]}`
(see [Teams](#teams) for the assignee). `type_id` is
required unless the project has exactly one issue type. `column_id` defaults to
the first backlog column. Title at most 300 characters, description at most
50000. Parents nest at most 8 deep. `201` with the issue; `422` for ids of
another project or invalid values.

### `GET /api/v1/projects/{key}/issues/{number}`

The issue plus `validation` (see [Validation on a task](#validation-on-a-task)),
`children` (`{number, title, column_id, archived}`), `links`
(`{blocks, blocked_by, related}`, see links below), `documents`
(`{id, title, link_id}`) and `workflow_steps`: one `{run_id, workflow_id,
workflow, version, node, link, round}` for each [agent workflow](#agent-workflows)
that started a run on the issue, taken from its latest such run (`[]` when there
is none). `original` is there for cards a person created (see [Intake
gate](#intake-gate)). `workflow` is the name now, `null` once the workflow is deleted. The
issue list does not have this field. While the project's [intake
gate](#intake-gate) is on there is also `readiness`: `{ready, in_wanted,
checks: [{check, passed, requirement}], standalone_reason, open_question,
status}`. A card that covers requirements of an [idea](#ideas) has `serves`:
`{idea, idea_title, idea_stage, idea_version, requirement_id, kind, text}` per
requirement, where `idea_version` is the version the card was planned from.

### `POST /api/v1/projects/{key}/idea-cards`

A person's new idea: `{"title", "description"}` (`description` optional). The
card is made in the project's column of the `idea` kind; a project without one
gets a column "Idea" first. The intake gate does not route an idea away. `201`
with the issue detail, `403` for an agent.

### A card with subtasks

A card with subtasks (not archived or canceled) is not built itself: a run that
would work on it is refused with `409`, mentions and chats excepted. Its column
follows its subtasks: a started column once one is started or completed, and
back to an unstarted one when none is and no run is at work on it. A card with
a card above it is completed with its last subtask. A card in the idea state or
canceled keeps its column.

A card with no card above it is not completed by its last subtask. Aurora starts
a run that checks the whole result, by the project's planner, or else the agent
whose run last succeeded under the card. The card is completed when that run
passes. When it fails or nobody can run it, the card stays open and people are
told; a change to the subtasks lets it be checked again, and a person may
complete the card without the check. An agent cannot move a card with subtasks
into a completed column (`403`).

### `PATCH /api/v1/projects/{key}/issues/{number}/readiness`

Body, any of: `links_reviewed` (`true`: the card's links as they are now were
reviewed; `false` withdraws it), `standalone_reason` (why the card needs no
blocking or related link), `open_question` (a question that must be answered
first), `triaging` (`true`: triage of this card in the wanted column is under
way; asking a question ends it). `null` clears the two texts. `200` with the
issue detail, `403` for an agent other than the triage agent on a card that
waits for triage, `422` for `triaging: true` on any other card.

### `GET /api/v1/projects/{key}/issues/{number}/blocks`

Why the card's work is blocked: every block an execution gate holds on it now
(see `docs/gates.md`), asked at the moment of the request, so the answer is
what the operation itself would get. Nothing is written. It asks about each
queued run of the card, each workflow firing of the card that is pending or
stopped at a limit whose marker is open, and, when an agent is assigned, that
agent moving the card into each other column. A person's own moves are not
asked about: a refused move answers with its reason. `200` with:

```json
{"project": "TRK", "issue": "TRK-4", "run_id": null,
 "blocks": [{"operation": "move_card",
             "about": {"kind": "move", "column_id": 4, "column": "Done", "agent_id": 7, "agent": "builder"},
             "gate": "confirmation",
             "reason": "completion refused: only a person can confirm this card; it is now ready for confirmation",
             "owner": "completion", "lasting": "permanent", "lift": {"by": "person"}}]}
```

`about` is `{"kind": "run", "run_id", "agent"}` (starting a queued run),
`{"kind": "firing", "firing_id", "workflow", "link"}` (a workflow link acting
on the card) or `{"kind": "move", "column_id", "column", "agent_id", "agent"}`.
`owner`, `lasting` and `lift` are as in the `gate.decided` event: `lift.by` is
`nobody`, `person`, or `person_or_agent_with` with the right in `lift.right`.
An empty `blocks` means nothing is blocked. `404` for an unknown card.

### `POST /api/v1/projects/{key}/issues/{number}/triage`

Decides about a card in the wanted column, for people and the project's
`triage_agent_id`. Body `{"outcome", "reason", ...}`:

| `outcome` | Further fields | What happens to the card |
|---|---|---|
| `ready` | any of `title`, `description`, `type_id`, `labels` and `areas` (the full sets), `blocked_by`, `related` (card numbers), `standalone_reason` | refined, its links marked as reviewed, any open question cleared, moved to the first `unstarted` column through the gate |
| `needs_info` | `questions` | stays; the questions become its open question and are listed in the comment; if a person created it, it is assigned to them and the comment mentions them |
| `split` | `cards`: 2 to 10 of `{title, description, type_id?, labels?, ready?}` | each is created in the wanted column and linked as related, a `ready` one moves on through the gate; the card is canceled |
| `duplicate` | `duplicate_of` (card number) | linked `duplicates` and canceled |
| `backlog` | | moved to the first `backlog` column other than the wanted one |
| `reject` | | canceled |

"Canceled" and "moved" mean the first column of that kind. `reason` is required.
Every outcome adds a comment with it and an `issue.triaged` event (`outcome`,
`reason`, `duplicate_of`, `cards`). The `original` text never changes. All of it
happens in one transaction: if any part is refused, the gate included, nothing
changes. `403` for another agent, `409` for a card that is not in the wanted
column or does not pass the gate, and for the triage agent when a person changed
the text after its run on the card began, `422` for fields that do not fit the outcome,
or an agent's text that mentions an agent. Answers `200` with the issue detail.

### `PATCH /api/v1/projects/{key}/issues/{number}`

Body, any of: `title`, `description`, `type_id`, `assignee_id` or `assignee`
(see [Teams](#teams)), `parent`,
`initiative` (initiative id), `priority`, `labels` (the full new set). `null`
clears `description`, `assignee_id`, `parent`, `initiative` and `priority`.
The column is changed with `move`. `200` with the issue detail. `409` for a
parent cycle.

### `POST /api/v1/projects/{key}/issues/{number}/move`

Body `{"column_id", "before"?, "after"?, "position"?, "note"?,
"skip_reason"?}` (`skip_reason`: see [Intake gate](#intake-gate)); at most one of
the three placements; `before` / `after` are issue numbers in the target column;
none puts the issue at the end. `note` is what a person should look at, used
only when the card needs confirmation (see "Human confirmation"). `200` with
the issue detail. An agent's move into a completed column is subject to the
project's completion policy and may answer `409` with a `refusal` (see
"Completion policy").

### `GET /api/v1/projects/{key}/issues/{number}/confirmation`

`{"state", "note", "changed"}`. `state` is `none` (not marked), `required`,
`ready` or `confirmed`; `note` is what to look at (only while `ready` or
`confirmed`); `changed` is the time of the last change, `null` for `none`.

### `PUT /api/v1/projects/{key}/issues/{number}/confirmation`

Body `{"required": true|false}`. A person marks the card as needing
confirmation, or removes the mark. Marking a card that is `required` or `ready`
changes nothing; marking a `confirmed` card makes it `required` again. `200`
with the state. Agents get `403`.

### `POST /api/v1/projects/{key}/issues/{number}/confirmation/confirm`

Body `{"column_id"?}` (a completed column; the first one by default). A person
accepts what the agent finished: the card becomes `confirmed` and moves into
the completed column. `409` unless the state is `ready`; agents get `403`.
`200` with the issue detail.

### `POST /api/v1/projects/{key}/issues/{number}/confirmation/send-back`

Body `{"reason"}`. A person is not satisfied: the reason is added as a comment
by that person, the state becomes `required` again and the card stays where it
is. `409` unless the state is `ready`; agents get `403`. `200` with the state.

### `POST /api/v1/projects/{key}/issues/{number}/archive`

Soft delete. `200` with the issue detail.

### `POST /api/v1/projects/{key}/issues/{number}/unarchive`

`200` with the issue detail.

### `GET /api/v1/projects/{key}/issues/{number}/events`

Query `limit` (default 50, at most 500). `{"events": [...]}`: the newest
events about the issue (changes, comments, links), oldest first. Event shape:
see Events.

### `GET /api/v1/projects/{key}/issues/{number}/change`

`{"change", "integration", "integration_allowed"}`. `change` is `null` when
the task has none (also for a task whose runs all predate changes; they are
not backfilled). `integration` is the newest attempt to integrate the change
(`null` when none): `{id, change_id, request_id, requested_by, target,
revision, state, result, files, message, created, updated}`, `state` one of
`integrated` (`result` is the target branch's new revision), `conflict`
(`files` the conflicting paths, sorted, at most 500; nothing changed),
`failed` (`message` says why) or `pending` (cut off; the same request id
finishes it). `integration_allowed` is the project's setting. The change
being worked on (`open` or `published`), else the newest:
`{id, project, number, provider, identifier, state, created, updated,
revisions}`. `provider` is `git`, `identifier` the branch of the run that
started the change, `state` one of `open`, `published`, `integrated`,
`abandoned`. `revisions`, oldest first, never change once written:
`{id, revision, run_id, created, files_changed, files, files_cut, subject,
base, remote}`
(`revision` is the provider's id, for git the commit; `files` the paths the
run changed, at most 500; `base` the revision the run started from, `null`
when not recorded; `remote` true when a worker made it). Read only: the end
of a run with a new commit is the only writer. See `docs/version-control.md`.

### `GET /api/v1/projects/{key}/issues/{number}/change/diff`

Query (both optional) `from`, a revision id of the change or `base` (the
default: the base of `to`'s run), and `to`, a revision id (the newest by
default). `{"diff": {from, from_label, to, files, added, removed,
truncated}}`: `from` the revision diffed from, `from_label` `base` or the id
asked for. Each file is `{path, from?, status, added, removed, binary, note,
patch?}`: `status` `added`, `modified`, `deleted`, `renamed` or `copied`
(with the old path in `from`) or `type_changed`; `added` and `removed` are
line counts, `null` for a binary file; `patch` is the file's unified hunks
(from its first `@@`), as text in the repository: escape it before showing.
`note` says why there is no `patch`: `binary`, `too_large` (over 256 KiB) or
`cut` (the whole diff is cut at 2 MiB); `truncated` is true when any file was
left out for size. Computed through the provider in the project's
repository on the server, read only, and kept per revision pair. `404`
without a change, `422` for a revision not in the change, `409` when the
project has no repository on the server or the repository does not have
the revision (a worker's run; its commits stay on that worker), `503` when
the provider fails.

### `GET /api/v1/projects/{key}/issues/{number}/change/files`

Query `revision` (optional, the newest by default). `{"files": ...}`: the
diff of the revision against its run's base, as above without any `patch`.

### `POST /api/v1/projects/{key}/issues/{number}/change/integrate`

Integrates the task's change into the project's base branch on the server:
the newest revision is joined to the branch (moved forward, or a merge
commit), or nothing changes and the conflicting files are recorded. Never
done by Aurora itself. No body. A person, or a registered agent with the
role `coordinator` that works in the project; any other agent and every
extension get `403`.

The request id (`Idempotency-Key`) is **required** (`422` without one): it
names the attempt, and the same request again answers what the first did
and never merges twice.

* `200` `{"integration": {...}}` (the attempt as in `GET .../change`) with
  state `integrated` or `conflict`.
* `409` `{"error", "blocks"}` when a gate blocks it, for example the
  project's "allow integration" setting is off (`integration_setting`), or
  the newest revision has no approval while the project requires review
  (`review_approval`; see `docs/review.md`).
  Nothing changes but the gate's decision; the same request id answers the
  same again. `blocks` are as in `GET .../blocks`.
* `503` `{"error", "integration"}` when the provider failed (state
  `failed`). Not kept: the same request id tries again.
* `404` without a change, `409` for a change that is no longer worked on,
  `422` (invalid) when the project has no repository on the server, no base
  branch, or no revision to integrate.

See `docs/version-control.md`.

### `GET /api/v1/projects/{key}/issues/{number}/change/reviews`

`{"reviews": [...]}`, the reviews of the task's change (the one
`GET .../change` answers), oldest first; empty without a change. A review is
`{id, change_id, revision_id, revision, state, opened_by, created, updated,
current, person_approvals, agent_approvals, reviewers, decisions}`:

* `state` `open`, `approved`, `changes_requested` or `rejected`. Each
  actor's newest decision counts: `rejected` once anyone rejected (final);
  else `changes_requested` while any actor's newest decision asks for
  changes; else `approved` once a **person** approved; else `open`.
* `revision_id` is the change revision's `id`, `revision` the provider's
  id. A review belongs to one revision, so approvals never carry over to a
  new one.
* `opened_by` is `null` when Aurora opened it because a run added a
  revision to a change whose previous review had reviewers.
* `current` is true for the review of the newest revision of a change still
  being worked on; only that review takes reviewers and decisions.
* `person_approvals` and `agent_approvals` count the people and the agents
  whose newest decision approves. An agent's approval is never counted as a
  person's and never makes a review `approved`.
* `reviewers` `[{user_id, name, kind, requested_by, requested}]`, `kind`
  `person` or `agent`.
* `decisions`, oldest first, never change: `[{id, actor_id, actor_name,
  actor_kind, decision, note, created}]`, `decision` `approve`,
  `request_changes` or `reject`; `actor_kind` is the actor's own kind.

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews`

Body `{}` or `{"revision": "<id>"}` (must be the newest revision). Opens the
review of the newest revision of the task's change and answers
`{"review": ...}`. The reviewers of the change's previous review are asked
again. A revision that has a review already answers it and changes nothing.
`404` without a change (or for a revision not in it), `409` for an older
revision or a change that is no longer worked on.

### `GET /api/v1/projects/{key}/issues/{number}/change/reviews/{review}`

`{"review": ...}`, one review of a change of the task. `404` when it is not
the task's.

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/reviewers`

Body `{"user_id": n}`, a person or an agent. `{"review": ...}`. Asking the
same reviewer again changes nothing. `404` for an unknown user, `422` for a
disabled one, `409` when the review is not `current`.

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/decisions`

Body `{"decision": "approve"|"request_changes"|"reject", "note"?: "..."}`
(note at most 2000 characters). `{"review": ..., "decision_id": n}`. The
decision is stored with the caller's own kind (person or agent), with its
event in one transaction; send an `Idempotency-Key` so that a retry records
it once.

* `approve` and `request_changes`: a requested reviewer, or the owner.
* `reject`: the owner, or a person member with write access. Agents cannot
  reject.
* Nobody approves a revision whose run they made (the run's agent), and only
  the owner approves one whose run they started; asking for changes to it is
  allowed.
* `403` for a caller the rules refuse, `409` when the review is not
  `current` or was rejected, `422` for a note that is too long.

Extensions may read reviews (`issues.read`) but not write them.

### `GET /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/comments`

`{"threads": [...], "open": n}`: the review's comment threads, oldest
first, and how many are not resolved. A thread is `{review_id, anchor,
resolved, resolved_by, comment}`:

* `anchor` is `null` for a general comment on the review, or `{path, side,
  line}` for a line of the reviewed revision's diff: `side` `old` for a
  removed line (numbered in the old file), `new` for an added or unchanged
  one.
* `resolved` is the time it was resolved (`null` while open), `resolved_by`
  the user who did.
* `comment` is the thread's first comment as `GET .../comments/{id}`
  answers it, with its `replies` oldest first. A deleted first comment
  stays while a reply hangs off it.

Review comments are ordinary comments of the task (body rules, mentions,
edits, deletion with `DELETE /projects/{key}/comments/{id}`, the
`comment.created` event with `review_id` and `anchor` added) but are left
out of `GET .../issues/{number}/comments`.

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/comments`

Body `{"body": "...", "path"?, "side"?, "line"?, "parent"?}`. Without
`path`, `side` and `line` the comment is general; with all three it is on
that line; a reply names `parent` (the thread's first comment) and no line.
Comments may be added to the review of any revision. `201` with
`{"thread": ...}`. The person who started the revision's run, the requested
reviewers and the people already in the thread get a `review_comment`
notification; never the writer, never an agent. `422` for a partial or bad
anchor, a reply to a reply or to a comment of another review.

### `PATCH /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}`

Body `{"body": "..."}`; the comment's author or the owner. `{"thread":
...}`.

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/resolve`

### `POST /api/v1/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/reopen`

Resolve or reopen the thread `comment` is in (its first comment or any
reply). Allowed for a requested reviewer, the revision's author (the run's
agent or the person who started the run), the thread's author and the
owner; `403` otherwise. Setting the state the thread has changes nothing.
Writes `review.thread_resolved` or `review.thread_reopened`. `{"thread":
...}`.

### `POST /api/v1/projects/{key}/issues/{number}/change/review-override`

Owner only (`403` otherwise). Body `{"reason": "..."}` (1 to 500 characters).
Lets the newest revision of the task's change be integrated without the
approval the project requires; `{"overridden": true}`, or `false` when that
revision was overridden already. `409` when the change is no longer worked on
or nothing blocks it, `422` for a missing or long reason. Records a
`gate.overridden` event on the task's card with the person and the reason. A
newer revision needs its own approval or override. It takes a request id. See
`docs/review.md`.

## Links

Issues of one project are linked by `blocks` (directed), `relates`
(symmetric) or `duplicates` (`from` is a duplicate of `to`). A link is `{id, kind, from: {number, identifier}, to: {...},
created, created_by}`. A linked issue as listed is `{link_id, number,
identifier, title, column_id, state_type, archived}`.

### `GET /api/v1/projects/{key}/issues/{number}/links`

`{"blocks": [...], "blocked_by": [...], "related": [...]}`, with `duplicates`
and `duplicated_by` when the card has such links.

### `POST /api/v1/projects/{key}/issues/{number}/links`

Body `{"kind": "blocks"|"relates"|"duplicates", "to": number | "KEY-n", "direction"?:
"blocks"|"blocked_by"}`. With `direction: "blocked_by"` (kind `blocks` only)
`to` blocks this issue. `201` with the link. `409` for a duplicate or a
`blocks` cycle, `422` for the same issue, another project or an unknown
`to`.

### `DELETE /api/v1/projects/{key}/links/{id}`

`204`.

### `POST /api/v1/projects/{key}/issues/{number}/follow-ups`

Asks another team or context for work the issue needs. Body `{"team"?,
"context_id"?, "title", "description"?, "done_when"?, "type_id"?, "priority"?}`, with `team`
(user id or name), `context_id` or both; the type defaults to the issue's.
`done_when` is added to the description as a `Done when:` line unless it has
one. An agent has to say both what to do and how to tell it is done (`422`
otherwise, also for a canceled or archived issue), and what it asks for is a
proposal: being given to a team this way starts no run, no workflow reacts to
its creation, and a person decides when it starts. A
task asked of a team is assigned to it and gets the area the team owns in the
project; `context_id` picks one when it owns several. In one transaction it
creates the task, as `POST .../issues` would
(the same rights, and the same routing to the wanted column), and makes it
block the issue. `201` with `{"created": true, "issue": {...}}`. While a task
for the same team or context with that title still blocks the issue and is not completed,
canceled or archived, it is returned with `"created": false` and nothing is
written. `422` for the issue's own context or team, an archived context, one of
another project or one the team does not own. In a workflow node's run it needs
the node right `create_cards`, and `delegate` when `team` is given.

### `GET /api/v1/projects/{key}/dependency-graph`

The issues of the project as nodes and its `blocks` links as edges, read only.
Query (all optional): `initiative` (an initiative id), `open` (`true` leaves out
completed and canceled issues), `q` (text the identifier or title contains,
ignoring case). Archived issues are never included. Response
`{"nodes": [...], "edges": [...], "cycles": [...], "truncated"}`.

A node is `{number, identifier, title, state_type, column, initiative_id,
assignee, layer, ready, cyclic}`. `column` is the name of the issue's column;
`assignee` is `null` or `{name, agent}`, where `agent` is true for an agent
user. `layer` is 0 for an issue nothing blocks and one more than its
deepest blocker otherwise, so the issues of one layer do not block each other
and a blocker always has a lower layer. `ready` is true for an issue in a
backlog or unstarted column with no open blocker (a blocker is open until it is
completed, canceled or archived); it is judged against the whole project, so a
filter never makes a blocked issue look ready. An edge is `{from, to}`, issue
numbers, `from` blocks `to`; only edges between two returned nodes appear.

`cycles` lists each group of issues (by number) that block one another in a
loop; their nodes have `cyclic: true` and share a layer. The write path refuses
a cycle, so this only shows data that came in another way. At most 1000 issues
are returned, lowest numbers first; `truncated` says more were left out.

### `GET /api/v1/projects/{key}/issues/{number}/areas`

The code the issue says it touches, and what its latest run that kept changes
did against it: `{"areas": [...], "run_id", "branch", "base_ref",
"changed_files": [...], "changed_files_cut", "state", "outside": [...]}`
(`branch` and `base_ref` are that run's working-copy branch and the branch it
started from; the issue page uses them for the merge commands it shows). A run
also carries `changed_paths` (the files, at most 500, or `null` when none were
listed), `changed_paths_cut` and `area_override`. `state` is `match` (every
changed file is inside a declared path), `mismatch` (`outside` lists the files
no declared path contains) or `unchecked` (nothing declared, no run recorded
files, or a name is among the areas that the project's map does not know).
`names` lists the named areas the issue declares that the map knows, each
`{name, prefixes}`; `unknown` lists the ones it does not. The comparison is made
when the answer is built, from the areas and the map as they are now; names are
expanded to their prefixes first.

`areas` is the task's own list. `context_paths` are the paths of its project
context (empty without one, or when it is archived) and `effective` is both
together, context first. The comparison, `names`, `unknown`, run holds and the
[validation policy](#validation) use `effective`. A run created while the
context has paths keeps that list until it ends.

An area is a folder or a file of the repository (`crates/aurora-store`,
`docs/api.md`; `/` or `\` separators, no `..`, `.` for the whole repository) or
a named area written `@name` (`@store`; letters, digits, `- _ . :`, compared
without case). Two paths overlap when they are equal or one is a folder that
contains the other (whole components: `crates/a` does not contain
`crates/ab`). A named area `@name` is the [project context](#get-apiv1projectskeycontexts)
called `name`: it is replaced by that context's paths before two areas are
compared. A name with no such context, or whose context has no paths, is unknown
and counts as touching everything.

### `PUT /api/v1/projects/{key}/issues/{number}/areas`

Body `{"areas": ["crates/aurora-store", "@docs"]}` replaces the list (at most
50 areas of at most 300 characters; they are normalised and repeats collapse).
`200` with the answer of `GET`. An unchanged list writes nothing;
`issue.areas_changed` `{areas}` is the event otherwise. It takes a request id.
`422` for an invalid area, or, once any context makes a name, for a name that no
context with paths has.

### `GET /api/v1/projects/{key}/contexts`

`GET /api/v1/projects/{key}/contexts` lists the project's contexts, including
archived entries and their agent links.

Issue creation and updates accept `context_id`. A null update clears the tag.
The issue listing accepts `?context_id=<id>`. After a project adds its first
context (one that only lists paths, with no instructions or agent links, does not
count), runs apply the task context only when the selected agent has an active
link. The run response includes `project_context_id`, `project_context_revision`,
`context_model` and `context_effort` when applicable. The context name and
instructions are captured when the run is enqueued.

### `POST /api/v1/projects/{key}/contexts`

Create a context as the owner. Pass `name` and optional `owns` (one line, at
most 200 characters, saying what it owns; agents of the other contexts are told
it too; absent on `PUT` keeps it, and it does not change the revision),
`instructions`, `archived` and `paths`.

`paths` are folders or files written like issue areas (at most 50; an `@name` is
refused). Every task in the context touches them, and a context whose name can
follow `@` (letters, digits, `- _ . :`) is that named area. Renaming it changes
what `@name` means: tasks and rules still using the old name then count it as
unknown.

### `PUT /api/v1/projects/{key}/contexts/{id}`

Replace the context's name, instructions, and archive state as the owner.
Archiving preserves issue tags and run history. `instructions` and `paths` each
replace what is stored when present and keep it when absent; changing only the
paths keeps the revision.

The agent team that owns the area, when its registry entry has
`manage_contexts`, may also call this to change `instructions` and `paths`.
`name` must be the current one, and `archived`, `owns` and `limit_paths` must be
absent or unchanged. Paths apply at once. Instructions become a new version that
waits for approval: the answer and the list keep the earlier text in
`instructions` and give the waiting version in `pending_version`, and runs are
told the earlier text only. Writing the text in force back withdraws what was
waiting.

Both writes take `limit_paths`: runs in the context may change only its paths
and the shared ones ([agents.md](agents.md#limiting-changes-to-a-contexts-paths)).
It is on for a new context unless `false` is sent, off for contexts that existed
before the switch, and absent on `PUT` keeps it. It does not change the
revision.

### `GET /api/v1/projects/{key}/contexts/{id}/versions`

The versions of the instructions, newest first: `version`, `instructions`, `by`
(absent for text from before versions were kept), `created`, `approved_by` and
`state` (`in_force`, `waiting` or `past`). For people and the owning agent team.

### `POST /api/v1/projects/{key}/contexts/{id}/approve`

`{"version": n}`: the owner puts the waiting version in force and gets the
context back. Errors: not the owner (403), no version yet (404), `n` is no longer
the newest version or the context is archived (409). Approving a version already
approved changes nothing.

### `GET /api/v1/projects/{key}/shared-paths`

`{"paths": [...]}`: the folders or files any context may change.

### `PUT /api/v1/projects/{key}/shared-paths`

`{"paths": [...]}` replaces the list (owner only, written like context paths)
and answers the stored one.

### `POST /api/v1/projects/{key}/issues/{number}/change/paths-override`

`{"reason": "..."}` (1 to 500 characters). The owner allows the newest revision
of the task's change to be approved and integrated although it changes files
outside its context's paths. Answers `{"overridden": true}`, or `false` when it
was allowed already. Errors: not the owner (403), no such change (404), a change
no longer worked on or a revision that keeps to its paths (409). A newer
revision needs its own.

### `POST /api/v1/projects/{key}/contexts/import`

Copy approved legacy instructions from `source_id` into a new context with the
given `name` as the owner. Pass any explicitly reviewed issue numbers in `issues`.
The imported context starts with an empty set of agent links.

### `PUT /api/v1/projects/{key}/contexts/{id}/agents/{agent}`

Set a link as the owner with optional `model` and `effort` overrides. Null or
omitted overrides inherit the agent's launch configuration. Send `{"unlink":true}`
to remove the link. The agent must have access to the project before it can be linked.

### `GET /api/v1/projects/{key}/areas`

The project's named areas: `{"areas": [{"name": "@store", "prefixes":
["crates/aurora-store"]}]}`, ordered by name; empty when there are none. Each
entry is a project context that has paths and a name that can follow `@`,
archived ones included.

There is no `PUT` on this address: names are changed through the project's
contexts (`POST` and `PUT /api/v1/projects/{key}/contexts`). Named areas that
existed before became contexts of the same name; where a context already had the
name, their paths were added to it.

### `GET /api/v1/projects/{key}/notes`

Which document the project pinned as its coordinator notes: `{"project":
"TRK", "pinned": null}` when none is, otherwise `"pinned": {document_id, title,
chars, revision, updated}`. The text is a normal document: read it with `GET
/projects/{key}/documents/{id}`, which keeps its own permission checks. Like
every project route, an agent that is not registered for the project gets
`403`.

### `PUT /api/v1/projects/{key}/notes`

Owner only (members and agents get `403`). Body `{"document_id": 12}` pins that
document as the project's coordinator notes and answers like `GET`. A project
has one pinned document: pinning another replaces it, pinning the pinned one
writes nothing. A document of another project or one that does not exist is
`404`; an archived document is `409`. The event is `project.notes_pinned`
`{document_id, title, previous?}`. It takes a request id.

### `DELETE /api/v1/projects/{key}/notes`

Owner only. Removes the pin; the document stays. `200` with the same body as
`GET` (`pinned` is `null`); nothing pinned writes nothing. The event is
`project.notes_unpinned` `{document_id, reason}` with reason `unpinned`.
Archiving the pinned document unpins it in the same transaction with the same
event and reason `archived`. It takes a request id.

### `GET /api/v1/projects/{key}/parallel`

Which open tasks of the project (not archived, in an unstarted or started
column, with no active run of their own) could run at the same time:
`{"can_run": [...], "must_wait": [...], "undeclared": [...]}`, each task
`{key, title, areas, reason}`. Tasks are taken in board order. `can_run` tasks
overlap no active or queued run of the repository and no task before them in
`can_run`; `must_wait` tasks have a `reason` (`touches the same code as DEMO-n`,
or `blocked by DEMO-n` for an open blocker); `undeclared` tasks declare no area,
so Aurora cannot tell what they touch and never holds them. At most 100 tasks
per list. The same lists are the `parallel.*` prompt variables of an agent
with a single context.

### `POST /api/v1/runs/{id}/start-now`

Owner or member (an agent's key gets `403`). Starts a run that waits for a
time now: the restart of a run that hit the usage limit (`not_before` is set,
see [agents.md](agents.md)). The run stays `queued` and the scheduler starts
it as soon as the gates and limits allow. `409` for a run that is not waiting
for a time, `404`. It takes a request id. A run shows `not_before`,
`restart_of` and `restart_attempt` (0 for any other run); an agent has
`auto_restart` (create and `PATCH /agents/{id}`).

### `POST /api/v1/runs/{id}/override-hold`

Owner or member (an agent's key gets `403`). Releases a run that is `queued`
because its card is blocked or it touches the same code as an active run (for
a blocked run the `gate.overridden` event names `blockers`): it is never held again and
starts when the limits allow (`area_override` is true on the run; event
`run.hold_overridden` `{issue}`, followed by a `gate.overridden` event on the
card with the person and the reason `Run anyway`, and the run's `gate.decided`
event, `allowed`, both caused by it; see `docs/gates.md`). `409` for a run that is not queued, `404`.
It takes a request id. Two working copies can still conflict when merged; the
hold lowers the chance, it does not remove it, and Aurora never merges working
copies by itself: the issue page shows merging a kept working copy as the next
step for a person, and where the project allows integration a person or a
coordinator may ask for it (`POST .../change/integrate`).

## Comments

A comment is `{id, issue: {number, identifier}, parent, author: {id, name,
kind}, body, created, edited, deleted, mentions: [{user_id, name}], replies}`.
Bodies are plain text, 1 to 20000 characters. `@name` mentions an existing
user and emits `mention.created`. Replies nest one level.

### `GET /api/v1/projects/{key}/mention-candidates`

`?q=` filters by a part of the name, any case; names starting with it come
first. At most 20 of `{name, kind}` (`human`, `agent` or `team`): people who are
not disabled, human teams that are switched on (not a person's own team), and
agents that are registered, enabled, mentionable and allowed on the project.
Names a mention cannot express (a space, for one) are left out.
Session only: any API key gets `403`.

### `GET /api/v1/projects/{key}/issues/{number}/comments`

Top-level comments in creation order, each with its `replies`.

### `POST /api/v1/projects/{key}/issues/{number}/comments`

Body `{"body", "parent"?: comment id}`. `201` with the comment. `422` when
`parent` is not a live top-level comment of the issue.

### `GET /api/v1/projects/{key}/comments/{id}`

One comment (a deleted comment has an empty body and `deleted` set).

### `PATCH /api/v1/projects/{key}/comments/{id}`

Body `{"body"}`. Author or owner only (`403`). `200`.

### `DELETE /api/v1/projects/{key}/comments/{id}`

Soft delete. Author or owner only. `204`.

## Artifacts

An artifact is a name on a card (unique per card) for a result that is not
source code: a screenshot, an icon, a report, a build. Each upload under it is
a numbered **revision**; revisions are never replaced or removed, though
retention can remove an old one's file (see [artifacts.md](artifacts.md)). An artifact
is `{id, issue: {number, identifier}, kind, name, created, created_by,
revision_count, latest, revisions}`; `kind` is `image`, `text`, `report`,
`build`, `file` or `link` (chosen from the media type when not given). A
revision is `{id, artifact_id, number, storage, sha256, reference, size,
media_type, run_id, source_revision, created, created_by, file_removed}`
(`file_removed` is when retention removed the file, else `null`). `storage` is
`file` (kept under the artifact folder by its SHA-256, so equal files are
stored once; `sha256` is set) or `external` (a URL or id in `reference`,
which is never fetched; size 0). `run_id` and `source_revision` say where the
file came from when known. Listing a card's artifacts leaves `revisions`
empty and gives the newest in `latest`.

A file is written to a temporary name, flushed and renamed to its hash
before the row and its events are written in one transaction, so a crash
leaves no partial file under a final name and no row without its file. A
whole file that no row points at (a crash between the two) is harmless.

Defaults, changed with `PUT /settings/artifacts`: at most 25 MiB per file
(`max_file_bytes`) and 1 GiB per project (`max_project_bytes`, every
revision that has its file counts, also a repeated file). The folder is `artifacts` beside the
database unless the setting `dir` (an absolute path) says otherwise.

### `GET /api/v1/projects/{key}/issues/{number}/artifacts`

The card's artifacts in creation order, each with `latest`.

### `POST /api/v1/projects/{key}/issues/{number}/artifacts`

The body is the file itself. Query: `name` (required, 1-200 characters, no
control characters), `kind`, `media_type` (else the `Content-Type` header),
`run` (a run of this card that made the file), `source_revision` (up to 100
characters). `201` with the artifact and its first revision. `409` when the
card already has an artifact of that name (add a revision instead), `413`
when the file is over the file limit, or does not fit the project total even
after retention (the message says which; nothing is stored), `422` for an empty file, a bad name or kind, a run
that is not the card's, or a media type that is not allowed. Allowed media
types: images (png, jpeg, gif, webp, avif, bmp, svg+xml), text (plain,
markdown, csv, html, xml), json, xml, pdf, zip, gzip, tar and
`application/octet-stream` for anything else. The request is not buffered by
the request-id layer; `Idempotency-Key` still works (the key is tied to the
method, path and query and to the file's hash and media type), so a repeated
upload answers the first result with `Idempotent-Replay: true`. `507` when the
disk is full.

### `GET /api/v1/projects/{key}/artifacts/{id}`

The artifact with all revisions, oldest first.

### `POST /api/v1/projects/{key}/artifacts/{id}/revisions`

The next revision: the body is the file; query as above except `name` and
`kind`. `201` with the artifact. Errors and repeat behaviour as for a new
artifact.

### `GET /api/v1/projects/{key}/artifacts/{id}/revisions/{number}/content`

The stored file. `404` for an unknown revision or an `external` one, `410`
when retention removed the file or it is missing from the folder. The answer states a media type only
if it is on the allow-list above (else `application/octet-stream`) and always
carries `X-Content-Type-Options: nosniff`, `Content-Security-Policy:
default-src 'none'; sandbox` and `Cross-Origin-Resource-Policy:
same-origin`. Plain raster images (png, jpeg, gif, webp, avif, bmp) and plain
text (plain, markdown, csv) are `Content-Disposition: inline`; everything
else, SVG and HTML included, is an `attachment`, so an uploaded file cannot
run script in the page's origin. The file name in the header is the artifact's
name with anything but letters, digits and `._- ` replaced by `_`.

### `GET /api/v1/settings/artifacts`

`{max_file_bytes, max_project_bytes, dir, default_dir, enabled}`.

### `PUT /api/v1/settings/artifacts`

Owner only. Body with any of `max_file_bytes`, `max_project_bytes` (bytes, 1
to 10 TiB; `0` goes back to the default) and `dir` (an absolute path; empty
goes back to the default) and `enabled` (`false` stops the first message from
telling agents about `attach_artifact` and refuses the tool). Files already stored stay where they are: move
them by hand when changing the folder. `200` with the settings, `403`,
`422`. A change writes `setting.changed`.

### Retention of a project

The rules are in [artifacts.md](artifacts.md).

### `GET /api/v1/projects/{key}/artifacts/retention`

`{settings: {max_total_bytes, max_revisions}, max_total_bytes, used_bytes,
would_free_bytes, would_remove}`. `settings` holds the project's own limits
(`null`: the server's size limit, no revision limit). `would_remove` is the
dry run: `{artifact_id, artifact, issue, revision, revision_id, size, sha256,
reason}`, `reason` being `too_many_revisions` or `over_size`.

### `PUT /api/v1/projects/{key}/artifacts/retention`

Owner only. Any of `max_total_bytes` and `max_revisions` (`0` clears). Answers
as `GET`; removes nothing. Writes `artifact.retention_changed` (entity
`project`).

### `POST /api/v1/projects/{key}/artifacts/retention/run`

Owner only. Removes what the dry run lists and answers `{removed}`. Each
removal writes `artifact.file_removed` `{artifact_id, revision_id, revision,
size, sha256, reason}` (entity `issue`).

### Reviewing a revision

Every revision has a `review_state`: `pending` (a new revision always starts
here), `approved` or `rejected`.

### `GET /api/v1/projects/{key}/artifacts/{id}/revisions/{number}/review`

`{revision, state, decisions}`; a decision is `{id, actor_id, actor_name,
actor_kind, decision, reason, counted, created}`.

### `POST /api/v1/projects/{key}/artifacts/{id}/revisions/{number}/review`

`{decision: "approve" | "reject", reason?}` (reason up to 2000 characters).
Write key. Only the newest revision of an artifact takes decisions (`409`
otherwise). Answers `{artifact_id, revision, state, decision_id, counted}`;
deciding the same way again with the same reason records nothing (`decision_id`
is `null`), and a repeated request id is answered from the request log. A
person's decision sets the state. An agent's decision is recorded (`actor_kind`
`agent`, `counted` `false`) but moves the state only while the project's "agent
approvals count" setting is on. Earlier revisions keep their decisions as
history.

### `GET /api/v1/projects/{key}/artifacts/{id}/revisions/{number}/comments`

The comments on one revision. They are comments of the card that its own
discussion leaves out.

### `POST /api/v1/projects/{key}/artifacts/{id}/revisions/{number}/comments`

`{body}`; a new comment on the revision, `201`.

### Artifact events

Events (entity `issue`): `artifact.created` `{artifact_id, name, kind}` and
`artifact.revision_added` `{artifact_id, revision_id, revision, storage,
size, media_type, sha256, run_id}`; a new artifact writes both.
`artifact.revision_decided` `{artifact_id, revision_id, revision, decision_id,
actor_id, actor_kind, decision, counted, from, to}` is written with the
decision. Delivery is at least once. An attachment by an agent's run also writes
`run.artifact_attached` `{artifact_id, name, revision, revision_id, issue}`
(entity `run`), and a revision has a `note` when the agent left one. The inbox
lists a card whose newest revision waits for review as a review request. MCP:
`list_artifacts`, `get_artifact`, `get_artifact_review` (reading) and
`attach_artifact`, see `docs/mcp.md`.

## Cycles

In the web interface, **Cycles** in a project's sidebar (`/p/{key}/cycles`)
lists the cycles and opens one (`/p/{key}/cycles/{id}`) with its goal (the
objective), "Done when" (the criteria) and cards, and how many cards are done
(in a completed column) and validated (their required checks passed on the newest
revision); canceled cards are not counted. The owner creates, edits, opens,
pauses and closes cycles there, and makes or adds their cards.

A cycle is a scope of work of one project: `{id, project_id, name, objective,
criteria, state, initiative_id, position, created, updated}`. `state` is
`planned`, `open`, `paused` or `closed`; `initiative_id` is null or an
initiative of the same project; cycles are listed by `position`, then `id`.
`name` is 1-200 characters and unique in the project; `objective` and
`criteria` (the completion criteria) are at most 100000 characters each.

Only the owner creates and changes cycles and says which cards are in them;
members and agents read (`403` on a write). A cycle gates nothing unless the
project asks for it (see [Agents start only cards of the open
cycle](#get-apiv1projectskeycycle-requirement)).

A card is in at most one cycle that is not closed, and stays listed in the
closed cycles it was in. The card's page names them, the board shows the cycle
that is not closed and filters by it, and putting a card in or out is an
`issue.updated` event with `changes.cycle`.

A project has at most one `open` cycle. The states move `planned` to `open` or
`closed`, `open` to `paused` or `closed`, and `paused` to `open` or `closed`.
`closed` is final, and a closed cycle cannot be changed. Deleting an initiative
takes it off its cycles.

A cycle holds trees. Putting a card in a cycle brings every subtask under it
that is not completed, canceled, archived or an idea; a branch can be put in
alone. A card created under, moved under or reopened under a card of a cycle
joins it. Closing a cycle carries its unfinished cards to the next cycle of the
list that is not closed (else the first such one; with none, to the next one
created), and the closed cycle keeps them.

The events `cycle.created`, `cycle.updated` (`{changes: {field: {from, to}}}`)
and `cycle.state_changed` (`{name, from, to}`) carry who did it and are the
audit trail.

### `GET /api/v1/projects/{key}/cycles`

`?state=` keeps one state. Returns the cycles.

### `POST /api/v1/projects/{key}/cycles`

Body `{name, objective?, criteria?, initiative_id?, position?}`. The cycle
starts `planned`, after the last one unless `position` is given. `201` with the
cycle; `409` when the name is taken, `404` for an initiative that is not of the
project.

### `GET /api/v1/projects/{key}/cycles/{id}`

The cycle.

### `GET /api/v1/projects/{key}/cycles/{id}/check`

What keeps the cycle from opening, without opening it: `{ready, problems,
proposals}`. `409` for a closed cycle. The rules:

- every card of the cycle is not canceled or archived, has a description, and
  has a team (today: an assignee or a project context; a card with subtasks is
  not built and needs none);
- no cards wait for each other in a circle, through `blocks` links and the tree;
- no card of the cycle is linked (blocks either way, relates, parent, subtask)
  to a canceled or archived card;
- its blockers, the blockers of the cards above it, its related cards and its
  subtasks are in the same cycle or done. The card above it and the cards it
  blocks may stay outside. `duplicates` links are not looked at.

A problem is `{kind, card, other, text}`; `kind` is `canceled`, `archived`,
`no_description`, `no_team`, `block_circle`, `link_to_canceled`,
`link_to_archived` or `linked_outside`, and `text` names the card and the fix.
A proposal is a card that would have to join: `{number, identifier, title,
column, reasons, cycle}`, where `cycle` is `{id, name, state}` of the cycle it is
in now, or null. Adding it moves it.

A cycle that is open can stop meeting the rules as cards and links change. A card
of it that is not done and has a problem is then not started: its runs wait
(`waiting_on: "cycle"`) until the problem is fixed, whatever the setting below
says, and the cycle's page lists the problems. Runs already going are left alone.

### `PATCH /api/v1/projects/{key}/cycles/{id}`

Any of `name`, `objective`, `criteria`, `initiative_id`, `position`; `null`
clears the two texts and the initiative. `409` for a closed cycle. A patch that
changes nothing writes no event.

### `POST /api/v1/projects/{key}/cycles/{id}/state`

Body `{state}`. Returns the cycle. Asking for the state it is in changes
nothing. `409` for a move the list above does not allow, or for opening while
another cycle of the project is open.

Opening (also again after a pause) checks the cycle first. With problems it is
refused with `409` and stays as it was; the body is `{error, problems,
proposals}`, the last two as from `check`.

### `PUT /api/v1/projects/{key}/issues/{number}/cycle`

Body `{cycle_id}`: a cycle of the project that is not closed, or `null` to take
the card out. The field must be there. The card leaves the cycle it was in, and
its unfinished subtasks come with it; `null` also takes out those that were in
the same cycle. Returns the issue as `GET` does; asking for what is already so
writes no event.
`404` for a cycle that is not of the project, `409` for a closed one. An open
cycle also refuses (`409`) a card that is canceled, archived, without a
description or without a team; its links are not asked, so that linked cards can
join one at a time.

### `GET /api/v1/projects/{key}/cycle-requirement`

`{"required": bool}`: whether agents start only cards of the project's open
cycle. Off by default. While it is on, a run of any other card waits in the
queue (`waiting_on: "cycle"`) and starts by itself once its card is in the open
cycle. Runs already going are left alone, also when their cycle is paused or
closed. "Run anyway" does not lift the wait. The same membership is the
condition field `in_open_cycle` of workflows and automations. See
`docs/gates.md`.

### `PUT /api/v1/projects/{key}/cycle-requirement`

Owner only (`403` otherwise). Body `{"required": bool}`; `200` with
`{"required"}`. A change writes `project.updated` `{require_open_cycle}`; the
same value again writes nothing. It takes a request id.

### `GET /api/v1/projects/{key}/coordinator`

`{"state", "daily_limit", "started_today", "model_agent_id", "daily_calls",
"calls_today", "waiting": [{"number", "title", "why"}]}`. The coordinator starts
the ready cards of the open cycle by itself, with no model involved. `state` is `off` (the default), `on` or `paused`;
`waiting` lists the open-cycle cards it does not take now.

A card is ready when it is in a backlog or unstarted column, its initiative is
approved and open, nothing blocks it, it has no open question, it meets the
cycle's rules, no run in progress touches the same areas and the day's limit
(UTC) is not used up. Cards are taken by priority, then board order: a card
without a team gets the team that owns its area, moves to the first unstarted
column, and its agent team's run starts. A human team's card is only moved. A
card is taken once per cycle. It wakes on events, and once a minute to find
stalled cards.

A card of the open cycle has stopped when it is in an unstarted or started
column, its agent team has run it before, no run of it is queued or going and
nothing else says what it waits for. A failed or interrupted run is tried once
more at once, a run that ended without finishing the card after 10 minutes;
the second start counts towards the day's limit. After that, and at once after
the 10 minutes for a canceled run, a budget stop or a change left waiting, the
coordinator asks in the inbox (`coordinator_question`), once per cycle. Events:
`coordinator.retried` and `coordinator.asked` `{issue_id, number, run_id}`.

### `PUT /api/v1/projects/{key}/coordinator`

Owner only (`403` otherwise). Body: any of `state`, `on` (`true` is `on`,
`false` is `off`), `daily_limit` (0 to 1000, 10 by default), `model_agent_id`
and `daily_calls` (see [model calls](#the-coordinators-model)). While it is
paused or off it starts nothing, and runs it had queued wait
(`waiting_on: "coordinator"`). Runs already going are left alone, and so are
starts made by assigning a team or by a workflow. A change writes
`coordinator.updated` `{state, daily_limit, model_agent_id, daily_calls}`; each
card it takes writes `coordinator.queued` `{issue_id, number, run_id}`. It takes
a request id.

### The coordinator's model

A model is called only for judgment, and only once the owner names one:
`model_agent_id` is `null` by default and nothing is paid for. It names a
registered agent that is enabled, runs on the server, works on the project, has
a `model`, and whose program can be kept from acting (today: Claude Code); any
other is refused with `422`. Only the agent's `command`, `model`, time limit
(at most 10 minutes) and cost limit are used, not its arguments or
instructions. The program is started in an empty folder with no API key, no MCP
server and its tools off; it reads the message on standard input and only its
reply is read. `daily_calls` (0 to 1000, 10 by default) is how many calls a day
(UTC) the project may make. Calls wait while the coordinator is paused or off.

The model acts by writing lines `TOOL {json}`; nothing else in its reply does
anything:

| Tool | In a call about | Effect |
|---|---|---|
| `retry_card` | a stopped card | One more start, within `daily_limit`. Not after a canceled run, a budget stop or a change left waiting. |
| `ask_owner` `{question}` | a stopped card | The question in the inbox (`coordinator_question`). |
| `answer` `{text}` | the owner's question | The answer. |
| `propose_card` `{title, description}` | either | A backlog card with nobody doing it, in the inbox (`coordinator_proposal`) until the owner accepts or refuses it. At most 3 a call. |

A stopped card that the rules would ask about gets one call per cycle instead.
A call that fails or decides nothing leaves the rules' question. A call the
server stopped during is not made again.

### `GET /api/v1/projects/{key}/coordinator/calls`

`{"calls": [{"id", "kind", "card", "question", "state", "answer", "decision",
"outcome", "error", "cost_micros", "message", "created", "finished"}]}`, the 50
newest, oldest first. `kind` is `stuck` or `question`; `state` is `queued`,
`running`, `done` or `failed`; `message` is what the model was sent.

### `POST /api/v1/projects/{key}/coordinator/calls`

Owner only. Body `{"question"}` (1 to 4000 characters); `201` with the queued
call. `409` when the coordinator is not on, no usable model is named or the
day's calls are used up. It takes a request id.

### `PUT /api/v1/projects/{key}/coordinator/proposals/{number}`

Owner only. Body `{"accepted": bool}`; `200` with `{"number", "accepted"}`.
Refusing moves the card to a canceled column. `404` when the coordinator did not
propose the card, `409` when it was decided the other way. It takes a request
id.

## Initiatives

An initiative is `{id, project_id, name, description, status, target_date,
created, updated, version, approved_version, progress, health}`; status is
`proposed`, `planned`, `active`, `paused`, `completed` or `canceled`;
`progress` is `{total, completed, canceled, started, open, done, done_ratio,
percent}`; `health` is `on_track`, `at_risk`, `off_track` or `none`. The text
(`description`) is at most 100000 characters.

**Pages.** Ideas have no pages of their own. The Initiatives page
(`/p/{key}/initiatives`) shows each initiative's stage (Sketch, Planned, In
progress, Paused, Done, Canceled), with an idea's own stage beside it, and
filters by stage; a title and a few lines add a sketch. The initiative's page
shows where it stands and the one next step, then the open questions, the text,
the requirements and the issues; an idea's proposal and evaluation have cards of
their own, and its discovery report opens from the proposal. The old
addresses lead there: `/p/{key}/ideas/{number}` to the idea's initiative,
`/p/{key}/ideas` and `/p/{key}/ideas/graph` to the list. Links between ideas are
read and changed over the API only.

**Sketches.** `proposed` is the sketch stage (the pages call it "Sketch"). Only
the owner, or an approver of the project (see [Ideas](#ideas)), moves a sketch
to another status, drops it (`canceled`), reopens a dropped one or deletes it;
an agent never does (`403`). Leaving the stage for any status but `canceled`
is the approval: it records `approved_version` and writes
`initiative.approved`. Anyone who may write edits a sketch; after its approval
an agent can no longer change its name, text, requirements or links, while a
person can, which leaves `approved_version` behind `version` until approved
again. Nor can an agent delete an approved initiative or set it to `completed` or
`canceled` (`403`); it may set the other statuses and `target_date`. An agent
cannot turn an initiative into a sketch after it was created.
`version` rises with every change of the name, the text or a requirement.

**Ideas.** Every [idea](#ideas) is one of these initiatives, and a change made
here or to its document links follows the idea's rules, with the idea's events:

* An agent changes the name, text, requirements, links and documents only while
  the idea is `draft` or `proposed` (`403`), a dropped one included. Editing what
  a delivered idea asks for reopens planning, and answering the last open
  question resumes it.
* A new `status` moves the stage as
  [the stage route](#post-apiv1projectskeyideasnumberstage) does: `planned`
  approves a sketch, `completed` confirms a delivered idea done, `canceled` drops
  it, and `proposed` leaves a sketch as it is. Only the owner or an approver does
  the first three, never an agent. A move the stages do not allow is `409`, as
  are `active`, which planning sets, and `paused`, which ideas do not have. An
  importer run again leaves an idea's status alone.
* [Approve](#post-apiv1projectskeyinitiativesidapprove) approves a sketch, or
  the edits of an idea in `approved`; edits made later in planning or delivery
  are approved by accepting a proposal.
* An idea is never deleted (`409`): drop it instead.
* `target_date` is the initiative's alone.

### `GET /api/v1/projects/{key}/initiatives`

Query `status`. Array of initiatives with progress and health.

### `POST /api/v1/projects/{key}/initiatives`

Body `{"name", "description"?, "status"?, "target_date"?}`. `201`.

### `GET /api/v1/projects/{key}/initiatives/{id}`

Query `limit`, `offset` for the issue page. The initiative plus `issues`
(`{number, identifier, title, column_id, state_type}`), `documents`,
`requirements` (`{id, text, kind, status, author_id, author_kind, created,
updated}`; an open question has kind `question`), `links` (`{id, kind, from,
to}` with initiative ids, from and to this one), `total`, `limit`, `offset`.
Documents are linked through the [document links](#documents).

### `POST /api/v1/projects/{key}/initiatives/{id}/approve`

Body `{"version"?}`. Approves a sketch, which becomes `planned`, or the edits
made to an approved one. `200`; `409` when `version` is not the current one, or
the initiative is canceled or never was a sketch.

### `POST /api/v1/projects/{key}/initiatives/{id}/requirements`

Body `{"text", "kind": "must"|"should"|"question", "status"?}`. `201`.

### `PATCH /api/v1/projects/{key}/initiatives/{id}/requirements/{requirement}`

Body, any of `text`, `kind`, `status` (`open`, `answered`, `covered`). `200`.

### `DELETE /api/v1/projects/{key}/initiatives/{id}/requirements/{requirement}`

`204`.

### `POST /api/v1/projects/{key}/initiatives/{id}/requirements/{requirement}/move`

Body `{"direction": "up"|"down"}`. Swaps the requirement with its neighbour; at
the end of the list nothing changes. `200` with the requirements in their order.

### `POST /api/v1/projects/{key}/initiatives/{id}/links`

Body `{"kind": "depends_on"|"part_of"|"conflicts_with"|"refines", "to": id}`,
read as "`id` depends on `to`". `201`. A cycle of `depends_on` or `part_of`
links and a repeated link are `409`.

### `DELETE /api/v1/projects/{key}/initiatives/{id}/links/{link}`

`204`.

### Planning an initiative

An approved sketch is planned by the [planner](workflows.md#planning-ideas). It
is then also an [idea](#ideas): approving a sketch in a project whose workflow
has a planner link gives it an idea number. From then on the idea's rules hold,
so it cannot be deleted, and `active` and `paused` cannot be set by hand. The
calls below are those of the idea, addressed by initiative id. They answer `409`
for an initiative that is not planned, and each body, rule and status code is
that of the idea call of the same name.

### `GET /api/v1/projects/{key}/initiatives/{id}/proposal`

As [the idea's](#get-apiv1projectskeyideasnumberproposal), and also returns
`number`, `stage`, `version` and `planner_attention`.

### `POST /api/v1/projects/{key}/initiatives/{id}/proposal`

As [the idea's](#post-apiv1projectskeyideasnumberproposal).

### `POST /api/v1/projects/{key}/initiatives/{id}/proposal/accept`

As [the idea's](#post-apiv1projectskeyideasnumberproposalaccept). Owner or
approver, never an agent. The cards join this initiative.

### `POST /api/v1/projects/{key}/initiatives/{id}/proposal/refuse`

As [the idea's](#post-apiv1projectskeyideasnumberproposalrefuse). Owner or
approver, never an agent.

### `POST /api/v1/projects/{key}/initiatives/{id}/questions`

As [the idea's](#post-apiv1projectskeyideasnumberquestions).

### `GET /api/v1/projects/{key}/initiatives/{id}/discovery`

As [the idea's](#get-apiv1projectskeyideasnumberdiscovery).

### `POST /api/v1/projects/{key}/initiatives/{id}/discovery`

As [the idea's](#post-apiv1projectskeyideasnumberdiscovery).

### `POST /api/v1/projects/{key}/initiatives/{id}/plan-again`

As [the idea's](#post-apiv1projectskeyideasnumberplan-again). Also takes an
approved sketch that is no idea yet (approved while the project had no planner)
and makes it one, so that it is planned.

### `PATCH /api/v1/projects/{key}/initiatives/{id}`

Body, any of `name`, `description`, `status`, `target_date`; `null` clears the
description and the target date. `200`.

### `DELETE /api/v1/projects/{key}/initiatives/{id}`

`204`; its issues stay and are unassigned from it (one `issue.updated` event each).

### The initiative.completed event

Written once each time an initiative becomes complete, in the transaction of
the change that completed it, with that change's actor: a person marks it
`completed`, or (unless it is `canceled`) its last open card reaches a
completed or canceled column, its last open card is archived or leaves it,
and at least one of its non-archived cards is in a completed column. A repeated
request, a change that keeps it complete and a replay of the event log write
nothing more. Once it stops being complete (a card reopened or added, or the
status changed from `completed`), the next completion writes the event again.
Deleting an initiative never writes it. Payload `{id, title, marked, cards}`:
`marked` is true when the status is `completed`; `cards` are the non-archived
cards in board order as `{number, identifier, title, state_type}`. Initiatives
already complete when the server was upgraded count as reported. An
[automation](#automations) rule can trigger on it and make a card with
`create_card`.

## Ideas

An idea is a free-form item of one project, apart from issues: `{id,
project_id, number, title, body, stage, version, approved_version, author_id,
author_kind, created, updated}`. Reading one idea adds `requirements`
(`{id, text, kind, status, author_id, author_kind, created, updated}`, a flat
list in the order people gave it on the idea's page, new ones last; `kind` is
`must`, `should` or `question`, `status` is `open`, `answered` or `covered`),
`links` (`{id, kind, from, to}`, idea numbers) and `documents`
(`{id, title, link_id}`). `author_kind` is `person` or `assistant`. `version`
rises with every change of the title, the text or a requirement.

An idea is an [initiative](#initiatives): the title is its name, the text its
description, and the version, requirements, links between ideas and documents
are the initiative's own, so a change on either side shows on both, under the
[same rules](#initiatives). The idea adds the number, the exact stage and the
author. The initiative's status follows the stage:

| Idea stage | Initiative status |
|---|---|
| `draft`, `proposed` | `proposed` (Sketch) |
| `approved`, `planning`, `needs_answers`, `breakdown_proposed` | `planned` |
| `in_delivery` | `active` |
| `done` | `completed` |
| `dropped` | `canceled` |

Initiative names are unique in a project and idea titles need not be: an idea
whose title is taken gets an initiative named `title (idea N)` and keeps its own
title. Renaming the initiative renames the idea.

**The idea calls stay.** The routes below and the [idea tools](mcp.md#list_ideas)
read and write these initiatives, with idea numbers and the idea permissions; an
initiative's id is not an idea number. What they change shows on the initiative,
and they allow nobody anything the initiative refuses: an agent approves nothing
and edits nothing past `proposed` through either.

**Upgrade.** The first start of this version moves every idea into an
initiative, after the usual backup and in one transaction. An idea that already
had one (from an accepted proposal) moves into it: the initiative keeps its
name, and its earlier description follows the idea's text, which may then be
longer than the limit until it is edited. Requirements and links between ideas
keep their ids.

It also says how far the idea is:

* `coverage`: one entry per `must` and `should` requirement, in their order:
  `{requirement_id, tasks, covered, finished}`. `tasks` are the cards made from
  the idea that cover it: `{issue, number, title, column, state, idea_version}`,
  with `state` `open`, `finished` (in a completed column, archived or not) or
  `out_of_plan` (canceled, or archived before it was completed). A requirement is
  `covered` when one of its cards is in the plan, and `finished` when it is
  covered and all of its cards in the plan are finished.
* `progress`: `{requirements, covered, finished, must, must_finished, tasks,
  tasks_finished}`. The requirement counts leave questions out; the task counts
  cover the idea's cards that are in the plan. The `status` of a requirement is
  set by people and does not count here.
* `offered_done`: true while the idea is `in_delivery`, a card of it is
  finished and every `must` requirement is finished (an idea without a `must`
  requirement needs all of its cards finished). The offer changes nothing by
  itself: a person confirms it.
* `delivered`: the idea has cards and every one of them in the plan is
  finished.
* `after_delivery`, only once the idea can be
  [evaluated](#post-apiv1projectskeyideasnumberevaluation) (`delivered` while
  `in_delivery`, or `done`): `awaiting_evaluation` (no note yet),
  `evaluation_proposed` (an agent's note waits for a person) or `evaluated`.
* `evaluation`, when the idea has one: its current evaluation note, as the
  `GET` of an idea's evaluation lists them.
* `difference`, only while the idea changed since the version of the last
  accepted proposal: `{from_version, to_version, text_changed, requirements,
  affected}`. `requirements` are the `added`, `changed` (with `was_kind` and
  `was_text`) and `removed` ones as `{requirement_id, change, kind, text}`;
  `affected` are the cards covering a changed or removed one: `{issue, number,
  title, state, requirements}`.
* `open_tasks`, only for a `dropped` idea: its unfinished cards that nobody has
  [decided on](#post-apiv1projectskeyideasnumberopen-tasks) yet.

The list and each idea have `planner_attention` while the idea waits for its
planner and the last planner run a link started on it ended without asking or
proposing: `{run_id, outcome, reason, at}`, `outcome` being `failed`,
`interrupted`, `canceled` or `empty` (it ended well but did neither), `reason`
the run's own end reason. Such a run is not started again by itself; a person
uses [plan again](#post-apiv1projectskeyideasnumberplan-again). The field goes
when planning goes on: a planner run starts, someone asks or proposes, or a
person plans again. Recording it writes an `idea.planner_needs_attention`
event.

Editing the title or text of an idea in `in_delivery`, or adding, rewording or
removing a `must` or `should` requirement, moves it back to `planning`. Order
and `status` changes do not.

An option of a removal request that would leave a requirement of an idea (not a
dropped one) without a card in the plan says so in its `warnings`.

Stages are `draft`, `proposed`, `approved`, `planning`, `needs_answers`,
`breakdown_proposed`, `in_delivery`, `done` and `dropped`. Anyone who may write
creates ideas, and edits them and moves them between `draft` and `proposed`
while they are in one of those. Later only people edit them (`403` for an
agent). Only the owner, or a person the owner made an approver of the project,
approves, drops or confirms done; an agent never does. Ideas are never deleted.

An approved idea is planned by whoever asks questions about it or proposes a
breakdown: a [planner node](workflows.md#planning-ideas) that a workflow starts,
or a person who may approve. Without such a workflow, or with the engine off (the
default), approving starts nothing. Questions become open `question`
requirements, the stage `needs_answers`, and a notification of `kind`
`idea_questions` to every enabled owner and the project's approvers. An idea in
`needs_answers` moves to `planning` as soon as none of its questions is `open`:
a person marks each one `answered`, or removes it. That changes the idea's
version, so a planner reads the idea again before it answers.

A proposal passes the check when every `must` requirement is covered by a task,
every task covers a `must` or `should` requirement, the dependencies form no
cycle (counting the `blocks` links there are between the cards they name), no
task has the title of another task or of an unfinished card of the project, and,
while the intake gate is on, every card the tasks would make and every card it
changes passes the readiness checks of its type, as it would be after accepting. A failing proposal sends the idea back to
`planning` with the reasons. Failed and refused proposals are counted per version
of the idea: a proposal that fails the check as the third or a later one of them
leaves the idea in `breakdown_proposed` for the owner, with a notification of
`kind` `idea_breakdown`, and no further proposal is taken until the owner refuses
that one or the idea changes.

Accepting a proposal puts in the idea's initiative one card per
task: type "Task" (else the project's first type), the label `size-S`, `size-M`
or `size-L`, a description with goal, done-when, the idea and its version and the
covered requirements, and a `blocks` link per dependency. The links count as
reviewed, on a changed card that got new dependencies too, and on another card
that gets a link only when its links were reviewed before. The cards enter like any new card of whoever accepted (the proposer,
when accepted automatically), so the intake gate routes and holds them as usual.
The idea moves to `in_delivery`.

The page of the idea's initiative (`/p/{key}/initiatives/{id}`) does the same through forms that call
the same store functions, with the same permissions: it shows the newest proposal
that is not accepted (its tasks with goal, done-when, dependencies and the
requirements they cover, its changes and removals of existing cards, and its
problems) with accept and refuse for the owner and approvers; the `difference`;
each open question with an answer field; for a dropped idea, its
`open_tasks` with a choice of `keep`, `park` or `remove` for the ticked cards;
and, while `planner_attention` is set, what happened with a link to the run and
a Plan again button for the owner and approvers. The initiatives list marks such
ideas "Planner needs attention".
Answering a question adds `Answer: ` and the answer below its text and marks it
`answered` in one change, as one `PATCH` of the requirement with `text` and
`status` would; an empty answer only marks it answered.

### `GET /api/v1/projects/{key}/ideas`

Array of ideas, ordered by number.

### `POST /api/v1/projects/{key}/ideas`

Body `{"title", "body"?}`. `201`, a draft.

### `GET /api/v1/projects/{key}/ideas/{number}`

The idea with its requirements, links and documents.

### `PATCH /api/v1/projects/{key}/ideas/{number}`

Body, any of `title`, `body`. `200`.

### `POST /api/v1/projects/{key}/ideas/{number}/stage`

Body `{"stage", "version"?}`. With `version`, `409` when the idea has been
edited since that version. `approved` (from `draft` or `proposed`, or again
after an approved idea was edited) records `approved_version`; `dropped` is
possible from every stage but `done`; `done` only while `offered_done` is true
(`409` otherwise). The planning stages are not set by request (`409`). `200`,
the idea.

### `POST /api/v1/projects/{key}/ideas/{number}/open-tasks`

Body `{"choice", "tasks"?}`: what happens to the unfinished cards of a dropped
idea (`409` in another stage). `keep` leaves them, `park` moves them to a
backlog column, `remove` opens a removal request for each. `tasks` are card
numbers; without it the choice is for every card in `open_tasks`. Cards that
have an answer already are left alone. Owner or approver. `200`, the idea.

### `POST /api/v1/projects/{key}/ideas/{number}/requirements`

Body `{"text", "kind", "status"?}`. `201`, the requirement.

### `PATCH /api/v1/projects/{key}/ideas/{number}/requirements/{id}`

Body, any of `text`, `kind`, `status`. `200`.

### `DELETE /api/v1/projects/{key}/ideas/{number}/requirements/{id}`

`204`.

### `POST /api/v1/projects/{key}/ideas/{number}/links`

Body `{"kind", "to"}` with `kind` `depends_on`, `part_of`, `conflicts_with` or
`refines`, read as "number depends on `to`". `409` when the link exists or
would close a cycle of `depends_on` or of `part_of` links. `201`, the link.

### `DELETE /api/v1/projects/{key}/ideas/{number}/links/{id}`

`204`.

### `POST /api/v1/projects/{key}/ideas/{number}/documents`

Body `{"document_id"}`, a live document of the project. `201`, the idea.

### `DELETE /api/v1/projects/{key}/ideas/{number}/documents/{id}`

`{id}` is the `link_id` of the attached document. `204`.

### `GET /api/v1/projects/{key}/ideas/{number}/proposal`

`{proposal, auto_accept, cards}`. `proposal` is the newest one or `null`: `{id,
idea_version, breakdown, created, created_by, problems, accepted, accepted_by,
initiative, duplicates}`; `problems` is empty when it passed, and `breakdown` is `{tasks:
[{key, title, goal, done_when, size, team, depends_on}], coverage: [{requirement_id,
tasks}]}`. `cards` lists what was made from the idea: `{issue, task,
idea_version, requirements}`.

The proposal format, as it is sent:

- `tasks`: at most 50 new tasks. `key` (1-40 characters, unique in the
  breakdown, not of the form `KEY-n` of the project) names the task inside the
  breakdown; `title`, `goal` and `done_when` are the card's text; `size` is
  `small`, `medium` or `large`. `depends_on` lists what has to be finished
  first: keys of tasks of the breakdown, or cards of the same project as
  `KEY-n` (any card that is not archived, not only the idea's).
  `team` is the name of who does it: a team, or a person for their own team.
  An agent team has to be on and allowed to work on the project. A task without
  one, or naming one that cannot take it, is a problem of the proposal, and a
  stored proposal made without teams can no longer be accepted: refuse it, so
  it is planned again. The card is made with that assignee (and the area the
  team owns there). Being given to a team this way starts no run: the card
  waits to be moved on, started or taken by hand.
- `coverage`: `[{requirement_id, tasks}]`, each `must` or `should`
  requirement at most once, `tasks` being task keys (or the idea's cards as
  `KEY-n`).
- `changes` and `removals`: only for an idea that has cards already (see below).

`422` when a dependency names a card of another project, a card there is not or
an archived one, the same task or card twice, a card it changes itself, or a
card the breakdown removes. A dependency cycle, also one that runs through the
existing `blocks` links of the cards named, is a problem of the proposal, not a
`422`.

For an idea that has cards already, `tasks` are only the new ones (none is
allowed), `coverage` may also name existing cards as `KEY-n`, and the breakdown
may have `changes: [{card, title?, goal, done_when, depends_on?}]` and
`removals: [{card, reason}]`, both for unfinished cards of the idea (`card` is
the number). A change's `depends_on` is as for a task and adds to the card's
blockers; links it has are kept.

`duplicates` is the existing work the proposal looks like repeating, found
when it was made: `{task?, kind, target, id, title, state, match, shared?}`.
`kind` is `card` (`target` is `KEY-n`, `id` its number, `state` the state type
of its column) or `initiative` (no `task`; `target` is its name, `state` its
status). `match` is `same_title` (the same words, ignoring case and
punctuation) or `similar_title` (at least two significant words in common and
at least half of all of them, listed in `shared`). The idea's own cards and
planning cards are not compared, and at most five matches are kept per task.
Duplicates fail nothing.

### `GET /api/v1/projects/{key}/ideas/{number}/discovery`

The idea's discovery reports, the newest version first: `[{id, idea_version,
existing, feasibility, dependencies, alternatives, risks, open_questions, size,
created, created_by}]`.

### `POST /api/v1/projects/{key}/ideas/{number}/discovery`

Body `{"version", "existing", "feasibility", "dependencies"?, "alternatives"?,
"risks"?, "open_questions"?, "size"}`: what the planner found out before it
proposes. `existing` and `feasibility` are 1-20000 characters, each list at most
30 entries of 1-2000 characters, `size` `small`, `medium` or `large`. Who may
call it is as for questions. The idea is in `approved`, `planning` or
`needs_answers` at `version` (`409` otherwise), and that version has no report
yet (`409`): a report is written once per version and never changed. `201`, the
report; an `idea.discovery_recorded` event.

### `GET /api/v1/projects/{key}/ideas/{number}/evaluation`

The idea's evaluation notes, the newest (the current one) first: `[{id,
idea_version, note, outcomes, status, author_kind, created, created_by,
confirmed?, confirmed_by?}]`. `outcomes` are `{requirement_id, verdict,
remark?}` with `verdict` `met`, `partly_met` or `not_met`; `status` is
`proposed` (an agent's note, not confirmed yet) or `confirmed`.

### `POST /api/v1/projects/{key}/ideas/{number}/evaluation`

Body `{"note", "outcomes"?}`: how the outcome of a delivered idea compares with
its requirements. `note` is 1-20000 characters; `outcomes` give a verdict on
`must` or `should` requirements of the idea, each at most once, with a remark
of at most 2000 characters (`422` otherwise). The idea is `delivered` while
`in_delivery`, or `done` (`409` otherwise). The owner or an approver writes a
confirmed note. An agent may only propose one, with the key of a workflow run
whose node has the right `plan_ideas` (`403` otherwise), and not once the idea
has a confirmed note (`409`). Every note is kept and the newest is the current
one. `201`, the note; an `idea.evaluation_written` event `{number, version,
evaluation_id, status}`.

### `POST /api/v1/projects/{key}/ideas/{number}/evaluation/{id}/confirm`

No body. Owner or approver (`403`), never an agent. Confirms a proposed note,
which must be the idea's current one (`409` when a newer one was written since,
`404` for an unknown id). Confirming a confirmed note changes nothing. `200`,
the note; an `idea.evaluation_confirmed` event `{number, version,
evaluation_id}`.

### `POST /api/v1/projects/{key}/ideas/{number}/questions`

Body `{"version", "questions"}` with 1-20 texts, about an idea in `approved`,
`planning` or `needs_answers` (`409` in another stage, or when `version` is not
the idea's). The owner, an approver, or an agent with the key of a planner run of
this idea whose node has the right `plan_ideas` (`403` for anyone else). `201`,
the idea.

### `POST /api/v1/projects/{key}/ideas/{number}/proposal`

Body `{"version", "tasks"?, "coverage"?, "changes"?, "removals"?}`: a breakdown,
or the difference for an idea that has cards, as described under the `GET`. Who
may call it is as for questions. The idea is in `approved`, `planning` or
`breakdown_proposed` (`409` otherwise, also for a stale `version` or after the
round limit); `422` when the breakdown names unknown tasks, requirements or
cards. It is checked at once. `201`, the proposal with its `problems`; a passing
one of a trusted idea with no cards yet is accepted already.

### `POST /api/v1/projects/{key}/ideas/{number}/proposal/accept`

Body `{"proposal_id"}`. Owner or approver (`403`), never an agent. `409` unless
it is the current proposal, the idea is in `breakdown_proposed` at the version
the proposal was made from, and it still passes the check. Accepting records
that version as `approved_version`. It makes the new cards, links the named
ones, rewrites the title and description of the changed ones, and opens a
[removal request](#get-apiv1projectskeyissuesnumberremoval) for each removal,
also when the project does not review removals; no card is removed by it.
Repeating it for an accepted proposal changes nothing. `200`, the proposal.

### `POST /api/v1/projects/{key}/ideas/{number}/proposal/refuse`

Body `{"proposal_id", "reason"}`. Owner or approver. Adds the reason to the
proposal's `problems` and moves the idea back to `planning`. `409` unless it is
the current proposal of an idea in `breakdown_proposed`. `200`, the proposal.

### `POST /api/v1/projects/{key}/ideas/{number}/plan-again`

No body. Owner or approver (`403`), never an agent. Asks the
[planner](workflows.md#planning-ideas) to plan the idea again, typically after
a run that left `planner_attention`: removes `planner_attention` and records an
`idea.planning_requested` event, which the planner link follows like an
approval. `409` when the idea does not wait for its planner (it is not
`planning`, or not `approved` at its approved version), when no workflow that
is on has a planner link, or while a planner run on the idea is queued or
running. Safe to repeat with the same request id. `200`, the idea.

### `PUT /api/v1/projects/{key}/ideas/{number}/auto-accept`

Owner or approver. Trusts the idea: a later proposal that passes the check is
accepted at once, as long as no proposal of the idea was accepted yet; changes
to existing cards always wait. `200`, `{"auto_accept": true}`.

### `DELETE /api/v1/projects/{key}/ideas/{number}/auto-accept`

Owner or approver. `200`, `{"auto_accept": false}`.

### `GET /api/v1/projects/{key}/idea-links`

Every link between the project's ideas.

### `GET /api/v1/projects/{key}/idea-approvers`

The people who may approve besides the owner:
`{user_id, name, created, created_by}`. Project settings
(`/p/{key}/settings/approvers`) lists them too, where the owner adds and removes
them.

### `PUT /api/v1/projects/{key}/idea-approvers/{user}`

Owner only. Makes the person an approver (`422` for an agent). `200`, the list.

### `DELETE /api/v1/projects/{key}/idea-approvers/{user}`

Owner only. `200`, the list.

## Documents

Markdown documents in a tree, with revisions. A document is `{id, project_id,
parent, title, body, position, revision, created, updated, created_by,
updated_by, archived}`; the detail adds `ancestors`, `children` (`{id,
title}`) and `links` (`{issues, initiatives}`). Titles are at most 200
characters, bodies at most 200000.

### `GET /api/v1/projects/{key}/documents`

Query `include_archived`. Flat list without bodies:
`{id, parent, title, position, revision, updated, archived}`.

### `POST /api/v1/projects/{key}/documents`

Body `{"title", "body"?, "parent"?: document id}`. `201` with the detail.

### `POST /api/v1/projects/{key}/documents/preview`

Body `{"body"}`. `{"html": "..."}`, rendered like the document page. Changes
nothing.

### `GET /api/v1/projects/{key}/documents/{id}`

The detail.

### `PATCH /api/v1/projects/{key}/documents/{id}`

Body, any of `title`, `body`, `parent` (`null`: top-level), `base_revision`.
A `base_revision` that is not the current revision is `409` (someone edited
meanwhile; read again and merge). Each change of title or body makes a new
revision.

### `POST /api/v1/projects/{key}/documents/{id}/move`

Body `{"parent"?, "before"?, "after"?, "position"?}`; `parent: null` means
top-level, absent keeps the parent; at most one of the last three (document
ids among the new siblings).

### `POST /api/v1/projects/{key}/documents/{id}/archive`

`200` with the detail.

### `POST /api/v1/projects/{key}/documents/{id}/unarchive`

`200` with the detail.

### `GET /api/v1/projects/{key}/documents/{id}/revisions`

Array of `{number, title, author_id, author, created, note, chars}`.

### `GET /api/v1/projects/{key}/documents/{id}/revisions/{number}`

`{number, title, body, author_id, author, created, note}`.

### `POST /api/v1/projects/{key}/documents/{id}/restore`

Body `{"revision", "base_revision"?}`. Makes the old revision current as a new
revision. `200` with the detail.

### `POST /api/v1/projects/{key}/documents/{id}/links`

Body: exactly one of `{"issue": number}` or `{"initiative": id}`. `201` with
`{id, document_id, kind, issue, initiative}`. `409` if already linked.

### `DELETE /api/v1/projects/{key}/documents/{id}/links/{link_id}`

`204`.

## Teams

Cards are given to teams. A team is `{user_id, name, sort, description, duty,
enabled, personal, agent_id, members: [{user_id, name}], areas: [{context_id,
project, name}]}`. `sort` is `agent` or `human`; an agent team has an `agent_id`
and no members. A human team that is not `enabled` is given no new card.
`personal` marks a person's own team. `duty` is `owner` or `role`. A registered agent sees only the areas of its
allowed projects. `{team}` in a path is the team's user id or its name.

A card's `assignee_id` is a team's `user_id`; `assignee` gives the name instead
(give one of the two). Naming a person means their own team, so a person is
never stored as assignee. Reading one issue gives `team`: `{user_id, name,
sort}`, or `null`.

`@name` of an agent team in a comment starts its agent as a mention of the agent
does. `@name` of a human team notifies its members (not the author) and starts
nothing.

### `GET /api/v1/teams`

Every team of both sorts, by name.

### `POST /api/v1/teams`

`sort` is required. A human team: `{"sort": "human", "name", "description"?,
"duty"?, "members"?: [user ids or names of people], "areas"?: [context ids]}`.
An agent team: `"sort": "agent"`, `duty`, `areas` and the fields of
`POST /api/v1/agents` (without `create_key`). `201` with the team.

### `GET /api/v1/teams/{team}`

One team.

### `PATCH /api/v1/teams/{team}`

Any of `name`, `description`, `duty`, `members`, `areas`; `members` and `areas`
replace the whole list. An agent team keeps its name and has no members (its
engine settings are changed with `PATCH /api/v1/agents/{id}`). A person's own
team keeps that person as its only member. A human team is switched on and off,
and deleted, under Settings > Teams.

### `GET /api/v1/projects/{key}/teams/{team}/base`

The base of an agent team in a project: `{project, team, in_use, waiting,
build}`, where `build` is the newest build (below) or `null`. Each
slot is `null` or `{id, map, commit, standing_mark, tokens, computer, folder,
made_by, made_at, approved_by, approved_at, unusable}`. `waiting` is a newer
base no person has approved yet; `in_use` stays until one is. `unusable` says
why a base cannot be used (the team's program, arguments, model, effort or fixed
folder changed since it was made, the team moved to another machine, or its
worker was removed or no longer takes the team's work), else `null`. `computer`
is where the session is: `this computer` or a worker's name. The agent program's session id
is never returned. One base per team and project, whatever areas the team owns;
a team of people has none (`422`).

In this answer each base also has `freshness`: `{out_of_date, reasons,
unchecked}`. A base is out of date when the standing text composed now has
another mark than its `standing_mark`, when its `commit` is no longer in the
repository, or when more than `far_commits` commits since it (on the project's
base branch) touch the folders of the team's areas. Every commit counts for a
team without areas, or with an area that names no folder. `reasons` says which
in words; `unchecked` says why the code could not be compared, else `null`. An
out-of-date base stays usable, and nothing rebuilds it.

### `GET /api/v1/settings/threads`

`{keep_days}`: how many days the agent threads of a closed card are kept,
`null` for ever.

### `PUT /api/v1/settings/threads`

Owner only. `{"keep_days": n}`, a whole number from 1 to 3650; `null` keeps
them for ever. `200` with the settings, `403`, `422`. A change writes
`setting.changed`.

### `GET /api/v1/settings/team-bases`

`{far_commits}`, 20 unless changed.

### `PUT /api/v1/settings/team-bases`

Owner only. `{"far_commits": n}`, a whole number up to 1,000,000; `null` goes
back to 20. `200` with the settings, `403`, `422`. A change writes
`setting.changed`.

### `POST /api/v1/projects/{key}/teams/{team}/base/build`

For a person; nothing else ever starts a build. Answers `202` with the build:
`{id, state, reason, commit, tokens, cost_micros, input_tokens, output_tokens,
duration_ms, exit_code, base_id, started_by, started_at, finished_at, worker,
waiting}`. `state` is `running`, then `succeeded`, `failed`, `canceled` or
`interrupted` (the server stopped, or the worker was lost); `reason` says why it
did not succeed. For a team placed on a worker it is first `queued` until a
worker claims it (see Remote runs), `worker` names that worker, and `waiting`
(only while queued) says why none has: no online worker, all busy, or an
`aurora-worker` too old to build a base, which is to be updated.

The team's program is told the base message (below) in a folder of its own, with
a checkout of the project's current commit that is removed afterwards, and gets
no key to the tracker. On success the result is the `waiting` base. A failed
process, no session id, an empty map, or a session over the token cap fails the
build and leaves the bases as they were. The program must report `stream-json`
lines. The team's timeout and budgets apply, and a build counts against the
limits of runs at once.

`409` while a build of this team in this project is going, or no run can start
now (a worker's limits are checked when it claims). `422` for a team of people,
a team turned off or with another program than Claude Code, a project without a
repository path, and for a team on a worker a project without a clone address or
a server without a public URL. `503` without the runner.

### `GET /api/v1/projects/{key}/teams/{team}/base/build/{id}`

That build.

### `GET /api/v1/projects/{key}/teams/{team}/base/build/{id}/transcript`

What the build's program wrote, as plain text; `404` when there is none.

### `POST /api/v1/projects/{key}/teams/{team}/base/build/{id}/cancel`

Cancels the build and ends its process; answers with the build. One that already
ended stays as it is.

### `GET /api/v1/projects/{key}/teams/{team}/base/message`

For a person: the message a build of that base is told, as `{project, team, text,
mark, token_cap}`. The text has the areas the team owns in the project (what each
owns and its folders), what the other areas own, the project rules and how to
work, then asks for a look around that changes nothing and ends in a compact map,
within `token_cap` tokens of context (30,000). `mark` changes exactly when the
text does. `422` for a team of people or one that may not work in the project.

### `POST /api/v1/projects/{key}/teams/{team}/base/approve`

`{"id"}`: takes that waiting base into use, replacing the one there. Approving
the one already in use changes nothing. `409` when `id` is neither or the base
is unusable.

### `DELETE /api/v1/projects/{key}/teams/{team}/base/{id}`

Drops that base, in use or waiting; one already gone changes nothing. Approve and
drop answer with the same object as the `GET`.

## Agents

The agent registry describes how an agent runs and what it may reach. It
holds no secrets: an agent's credentials are its keys, which stay in the keys
endpoints. An agent is `{id, user_id, name, description, on_assign,
on_mention, enabled, max_concurrent, timeout_seconds, max_run_seconds,
max_cost_micros, projects, context_mode, manage_contexts, manage_automations, manage_workflows, role, placement, tool, created, updated}` plus, for the owner only, `{command, args, model, instructions,
work_dir}`. Everyone else gets the first set (the command, arguments,
instructions and working directory are redacted). `projects` is the sorted
list of allowed project keys.

**An agent with no allowed project can access no project at all.** The empty
list is not "all projects". See Authentication for the effect on the agent's
key.

Limits: `command` 1-500 characters, at most 50 `args` of at most 2000
characters, `instructions` at most 20000, `work_dir` (absolute path) at most
1000, `description` at most 1000, `model` at most 200, `max_concurrent` 1-16
(default 1), `timeout_seconds` 60-86400 (default 3600), `max_run_seconds` 1-86400 and
`max_cost_micros` at least 1 (budget limits, default none; see Runs). `on_assign` and
`on_mention` default to true, `enabled` to true. `context_mode` is `multi`
(default: named contexts, for a builder) or `single` (one lasting context, for a
coordinator); `manage_contexts` (default false) lets the agent's own keys create
and edit its contexts (see Agent contexts); `manage_automations` (default false,
set by the owner) lets it manage the automation rules of the projects on its
list (see Automations); `manage_workflows` (default false, set by the owner)
does the same for agent workflows. `role` is `worker` (default) or `coordinator`, set by the
owner; it grants nothing the registry does not already allow. `placement` is
`server` (default: this server's runner starts the agent's runs) or `worker`
(a remote worker claims them; see Remote runs); `tool` names the tool a worker
must have (`claude`, `codex` or a custom tool, 1-40 characters of `A-Z a-z 0-9
. _ -`) and is required with `worker`. An agent with
contexts cannot be deleted, only disabled.

### `GET /api/v1/agents`

Array of agents by id, redacted unless you are the owner. A registered agent
sees only its allowed projects in each `projects` list.

### `POST /api/v1/agents`

Owner only (`403` otherwise). Body: `name` (creates the agent user in the same
transaction) or `user_id` (registers an existing agent user, once), `command`,
and optionally `description`, `args`, `model`, `instructions`, `work_dir`,
`max_concurrent`, `timeout_seconds`, `max_run_seconds`, `max_cost_micros`,
`on_assign`, `on_mention`, `enabled`, `context_mode`, `manage_contexts`, `manage_automations`, `manage_workflows`, `placement`, `tool`, `projects`, and `create_key`. `201` with the agent. With `"create_key": true`
the response is `{"agent": {...}, "key": "aur_...", "key_info": {...}}`: a
`write`-scope key named "agent key", shown once, created in the same
transaction (`Cache-Control: no-store`). `409` for a taken name or an already
registered user, `404` for an unknown `user_id`, `422` for an invalid field,
an unknown project key in `projects`, or a user that is not an agent.

### `GET /api/v1/agents/{id}`

One agent, redacted unless you are the owner. `404`.

### `PATCH /api/v1/agents/{id}`

Owner only. Any of the create fields except `name`, `user_id` and
`create_key`; only the fields present change. `model`, `work_dir`,
`max_run_seconds`, `max_cost_micros` and `tool` accept `null` to clear. `projects` replaces the whole set. `200` with the agent. A
patch that changes nothing writes nothing and emits no event.

### `DELETE /api/v1/agents/{id}`

Owner only. Removes the registry entry only: the agent user and its keys stay,
and the user is no longer restricted (see Authentication). The agent's prompt
template overrides go with it. `204`.

### `POST /api/v1/agents/{id}/enable`

Owner only. `200` with the agent; repeating it changes nothing.

### `POST /api/v1/agents/{id}/disable`

Owner only. `200` with the agent. The agent's keys then get `403` "agent is
disabled" on everything except `GET /api/v1/auth/me`, and no run is started
for it. Repeating it changes nothing.

## Prompt templates

The first message of a run is rendered from a template, so an agent starts
with the issue, why it was started, the recent comments, the open blockers and
the project's rules, and a person can change what it says. The runner (see Runs)
calls one function, `aurora_store::prompt::render_prompt`, and stores what it
returns.

**Which template applies**, most specific first:

1. the agent's override for the issue's project and issue type,
2. the agent's override for the issue's project,
3. the agent's own `instructions`, unless blank,
4. the built-in default (`default_template` of `GET /prompt/variables`).

An override always names a project, because an issue type belongs to a project;
the agent-wide default is the `instructions` field of the agent. There is one
override per (agent, project) and one per (agent, project, issue type).
Overrides and instructions are owner-only text: members and agent keys cannot
read or change them (`403`), and events carry only their length, never the
text. Deleting an issue type that an override points at is refused with `409`.

**The language.** Plain text with tags in double braces:

| Tag | Meaning |
|---|---|
| `{{name}}` | Inserts a variable (see the table below). Numbers and booleans are written as `12`, `true`. |
| `{{#if name}}...{{else}}...{{/if}}` | Renders the first part when the value is true: a non-empty text or list, `true`, or a number other than 0. `{{else}}` is optional. |
| `{{#each list}}...{{/each}}` | Repeats the body for each item. Inside, `{{this}}` is the item of a text list, `{{this.field}}` a field of a record item, `{{@index}}` the position from 0. `this` is always the innermost loop. |
| `{{!-- note --}}` | A comment; dropped. |
| `\{{` | A literal `{{`. |

A block tag or comment alone on its line removes the whole line, so templates
can be laid out readably. There are no expressions, comparisons or includes,
and nothing is executed. The output is plain text and is not escaped.
**A value is inserted as it is and is never scanned again**: an issue
description that contains `{{issue.title}}` stays that text, so nobody can
inject tags through an issue or a comment.

**Validation** is strict and names the problem with its line and column in the
`422` message, for example "unknown variable `issue.titel`; see the list of
available variables (line 2, column 4)". It catches unknown variables or
fields, a list printed as text, `this` or `@index` outside a loop, an unclosed
or unmatched block, more than one `{{else}}`, and tags that are not tags.
Instructions are validated the same way when an agent is created or updated,
and a saved template is always valid (the `prompt_templates.valid` check of
`aurora check` proves it).

**Limits.** A template has at most 20000 characters and blocks nest at most 4
deep. The rendered message has at most 200000 characters. The context is
bounded too: the last 30 comments that are not deleted (each cut at 4000
characters, with `comments.omitted` counting the older ones) and at most 100
items in any other list. When the message would be longer than the limit it is
not refused but shortened, largest first: the longest text among all values is
repeatedly halved (never below 200 characters) and ends with `… [truncated]`
until the message fits; only a template that is too long by itself (a loop
over a loop) has its output cut at the limit with the same marker. `truncated`
in the result says that anything was cut or left out, including comments and
list items beyond the bounds.

**Variables.** Names are flat, with dots (`issue.title`, `trigger.comment`).
`GET /prompt/variables` serves this table from the code that validates
templates, and a test checks that every name is listed here.

| Variable | Type | Meaning |
|---|---|---|
| `issue.key` | text | The issue key, e.g. `DEMO-12`. |
| `issue.number` | number | The issue number within its project. |
| `issue.title` | text | The issue title. |
| `issue.description` | text | The description (may be empty). |
| `issue.type` | text | The issue type's name. |
| `issue.column` | text | The name of the issue's column. |
| `issue.state_type` | text | `backlog`, `unstarted`, `started`, `completed` or `canceled`. |
| `issue.priority` | text | `urgent`, `high`, `medium`, `low`; empty when none. |
| `issue.assignee` | text | The assignee's name; empty when unassigned. |
| `issue.labels` | list of text | The label names (`{{this}}`). |
| `issue.parent` | text | The parent's key; empty for a top-level issue. |
| `issue.children` | list | Sub-issues not archived; items have `key`, `title`, `state_type`. |
| `issue.areas` | list of text | The folders the issue touches (`{{this}}`), at most ten and then the totals, never a list of files; in a template that places `standing`, only the issue's own areas beyond its context's paths. Empty when none. |
| `standing` | text | What holds for every run of a session: the area of the task's context (what it owns and its folders), the other contexts, the project rules and how to work. A resumed session gets it again only when its text changed. The built-in text ends with it; a template of your own that does not use it is sent as written, every run. |
| `parallel.can_run` | list | Coordinator only (an agent with a single context; empty for others): open tasks that overlap no active or queued run and no earlier task here; items have `key`, `title`, `areas` (comma separated), `reason` (empty). |
| `parallel.must_wait` | list | Coordinator only: open tasks that must wait; items as `parallel.can_run`, `reason` says why. |
| `parallel.undeclared` | list | Coordinator only: open tasks that declare no area; items as `parallel.can_run`. |
| `issue.url` | text | The issue's page: absolute with a public URL, otherwise `/p/KEY/N`. |
| `project.key` | text | The project key. |
| `project.name` | text | The project name. |
| `project.readiness_checks` | text | One line per readiness check of the card's issue type; empty while the intake gate is off. |
| `removal.facts` | text | While the card has an open removal request: the request, linked cards, documents, initiative, runs and plan version; otherwise empty. |
| `project.rules` | text | The project's rules text (may be empty). |
| `coordinator` | boolean | True when the agent's role is `coordinator` and it is registered for the project; the five variables below are filled in only then. |
| `project.notes` | text | Coordinator only: the text of the document the project pinned as its coordinator notes, at most 32 KiB (a longer text is cut and ends with a marker that links the whole document); empty when nothing is pinned. |
| `handoffs` | list | Coordinator only: the last agent comment on each card in a completed column, newest 20 first; items have `key`, `title`, `url` (the comment), `created` (ISO-8601 UTC), `line` (its first line, cut at 200 characters). |
| `board.counts` | list | Coordinator only: cards per state type in the order backlog, unstarted, started, completed, canceled (archived cards are not counted); items have `state_type`, `count`. |
| `board.needs_person` | list | Coordinator only: open cards labelled `decision` or waiting for a person's confirmation, by number, at most 20; items have `key`, `title`, `reason`. |
| `board.needs_person.omitted` | number | Coordinator only: how many such cards the cap left out. |
| `initiative.name` | text | The issue's initiative; empty when none. |
| `comments` | list | The last 30 comments not deleted, oldest first; items have `author`, `kind` (`human` or `agent`), `created` (ISO-8601 UTC), `body`, `is_trigger`. |
| `comments.omitted` | number | How many older comments are not in `comments`. |
| `links.blocks` | list | Issues this issue blocks; items as `issue.children`. |
| `links.blocked_by` | list | Issues that block this one, finished or not. |
| `links.related` | list | Related issues. |
| `blockers` | list | Only the blockers still open (not completed, canceled or archived). |
| `documents` | list | Documents linked to the issue, not archived; items have `title`, `id`. |
| `trigger` | text | Why the run started: `assigned`, `mentioned`, `schedule` or `manual`. |
| `trigger.assigned` | boolean | True for an assignment. |
| `trigger.mentioned` | boolean | True for a mention. |
| `trigger.schedule` | boolean | True for a schedule. |
| `trigger.manual` | boolean | True when a person started the run. |
| `trigger.workflow` | text | The workflow step or block that started the run, in words; empty for any other run. |
| `trigger.comment` | text | The comment that mentioned the agent; empty otherwise. |
| `trigger.actor` | text | Who caused the run; empty when unknown. |
| `agent.name` | text | The agent's name. |
| `workdir` | text | The run's working copy (its git worktree folder, see Runs); empty when the run has none of its own. |
| `run.id` | text | The run's id; empty in a preview. |
| `run.branch` | text | The git branch of the run's working copy; empty when it has none. |
| `context.name` | text | The name of the agent context the run uses; empty when it uses none. |
| `context.resumed` | boolean | True when the run continues the saved session of its context, so earlier work exists. |
| `context.instructions` | text | The context's instructions when this run is to be told them (a fresh session, or the first run after they changed, and a person approved them); empty otherwise. |
| `workflow.message` | text | The message of the [workflow](workflows.md) node that started the run; empty for any other run. |
| `validation.policy` | boolean | True when the project's validation policy says something about the checks of this task. |
| `validation.now` | list of text | Test definitions the policy runs for each change of the task. |
| `validation.completion` | list of text | Test definitions the policy runs before the task is finished. |
| `validation.postponed` | list | Test definitions left for a later trigger: `name` and `to`. |
| `artifacts.enabled` | boolean | True while artifacts are on (the default), so the agent can hand in files with the MCP tool `attach_artifact`. |
| `server.url` | text | The MCP endpoint: absolute with a public URL, otherwise `/mcp`. |
| `now` | text | The current time, ISO-8601 UTC. |

Links are absolute only when the server is started with `--public-url <url>`
(or `AURORA_PUBLIC_URL`), an `http` or `https` address without user info, query
or fragment; a trailing slash is dropped. Otherwise they stay relative.

**What the runner supplies.** `render_prompt(conn, now,
&PromptRequest)` takes the agent, the issue (`project` key and `number`), the
trigger (`TriggerCtx`: kind, optional mentioning comment, optional actor),
`workdir`, `run_id`, `public_url` and, when a person edited the message by
hand, `override_template`. It is read-only, runs a fixed number of queries and
returns `{text, chars, template_source, template_id, truncated,
variables_used}`; the run stores exactly that text and `template_source` /
`template_id`, so a later edit of the template never changes what a past run
was told. It fails with `404` (unknown agent, project or issue) or `422` (the
comment is not on the issue, or the stored template no longer validates).
The run stores the text it was sent (`message` of `GET /runs/{id}`) and a person
can start a run with an edited message (`message` of `POST /agents/{id}/runs`).

### `GET /api/v1/agents/{id}/templates`

Owner only (`403`). `{"default_source": "builtin" | "agent", "templates": [...]}`
where `default_source` says what applies when no override matches, and each
template is `{id, agent_id, project, issue_type_id, issue_type, body, created,
updated}` ordered by project key, the project-wide override before the
per-type ones. `404` for an unknown agent.

### `PUT /api/v1/agents/{id}/templates`

Owner only. Body `{"project": "KEY", "issue_type_id"?: n, "body": "..."}`
creates the override for that scope (`201`) or replaces its text (`200`), with
the template as the body. Saving the text that is already stored writes
nothing. Takes a request id (see Idempotency). `403`, `404` for an unknown
agent, `422` for an unknown project or issue type, an issue type of another
project, an empty text, more than 20000 characters or a template that does not
validate (the message has the line and column). One `prompt_template.saved`
event with `{agent_id, project, issue_type, created, body: {changed, chars}}`.

### `DELETE /api/v1/agents/{id}/templates/{template_id}`

Owner only. `204`; `404` when the template does not exist or is another
agent's. One `prompt_template.deleted` event. Takes a request id.

### `POST /api/v1/agents/{id}/prompt-preview`

The exact message a run of this agent would get for an issue, without
starting anything (use `POST /agents/{id}/runs` to start). Owners and members may ask; an agent's key gets `403`.
Body `{"project": "KEY", "number": n, "trigger"?: "assigned" | "mentioned" |
"schedule" | "manual" (default "manual"), "comment_id"?: n, "template"?:
"..."}`; `template` renders that text instead of the stored one (an unsaved
edit). `200` with `{text, chars, template_source, template_id, truncated,
variables_used}` where `template_source` is `builtin`, `agent`, `project`,
`project_type` or `inline`. `404` for an unknown agent, project or issue,
`422` for a template that does not validate (with line and column), an unknown
trigger, or a `comment_id` that is not a comment of the issue. It changes
nothing, writes no event and ignores a request id. `workdir` and `run.id` are
empty in a preview. It is a `POST`, so a key with read scope cannot use it.

### `GET /api/v1/prompt/variables`

Any signed-in user. `{"variables": [...], "limits": {...},
"default_template": "..."}`: each variable is `{name, type, description,
example}` with `type` one of `text`, `number`, `boolean`, `list`; a list also
has `item` (`text` or `record`) and, for records, `fields: [{name, type,
description}]`. `limits` has `max_template_chars`, `max_depth`,
`max_output_chars`, `max_comments` and `max_comment_chars`.

### `PUT /api/v1/agents/{id}/chat-rules`

Owner only. Body `{"rules": "..."}`, at most 4000 characters, empty to remove
them. The text is added to the first message of every [chat](#chats) with the
team. `204`. One `agent.chat_rules_changed` event when the text changes. Takes a
request id.

## Chats

A chat is between one person and one team, belonging to a card and separate
from its comments. Aurora keeps the messages. Each message of the person starts a
run that only reads and answers (a read-only key and no working copy), except
that a team with `creates_tasks` [plans](#planning-in-a-chat); it is not
the card's active run and is not held by blockers, cycles or the idea state. A
run whose saved session has seen the chat is sent what is new, any other run the
whole conversation. An answer may end with a line starting `COMMENT:`; what
follows is posted to the card's comments as the team's. Only the person whose
chat it is can read or write it.

A chat with its messages is `{id, project, number, agent_id, team, person_id,
created, messages: [{id, from_team, body, comment_id, created}], turn, rules}`.
`turn` is `null` or `{run_id, status, error}`: the run for the newest message.
`plans` says whether the team may add subtasks from this chat.

### Planning in a chat

An agent team creates or proposes cards only with the right `creates_tasks`
(`PATCH /agents/{id}`, owner only). No team has it but the built-in planner.
Without it, REST, MCP, `create_follow_up`, a triage split and a `PROPOSE` line
in advice are refused (`403`, or a line saying so in the posted advice). A
workflow's own create action, and a node run limited to rights the owner gave
it (`create_cards`, `triage`), do not need it.

The run of a chat with a team that has the right may call `create_issue`,
`update_issue`, `link_issues` and `unlink_issues` over MCP, although its key
only reads: cards under the chat's card, at any depth, and nothing else. A new
subtask needs a `parent` there, takes no column or initiative, and starts
nothing. An update changes title, description, type, parent, priority and labels.
A link has both ends under the card.

### `POST /api/v1/projects/{key}/issues/{number}/chats`

A person only (`403` for an agent's key). Body `{"agent": id}`. `201` with the
person's chat with that team on the card, made when there is none. `{"agent": 0}`
is the planner: a team with `creates_tasks` working in the project, else the
built-in `planner`, made or added to the project then (`422` when it is switched
off). `422` when
the team is off or does not work in the project. A new chat writes one
`chat.started` event. Takes a request id.

### `GET /api/v1/chats/{id}`

The chat with its messages. `404` for anyone but its person.

### `POST /api/v1/chats/{id}/messages`

Body `{"body": "..."}`, 1 to 8000 characters. `201` with the chat. `404` for
anyone but its person, `409` while the message before is not answered yet, `503`
on a server without a runner. One `chat.said` event, and the run's own events.
Takes a request id.

## Agent contexts

A context is an agent program's own saved session, kept so the agent can carry
its working memory from one task to the next. Aurora only stores, names and
describes it: the saved-session reference is opaque and never interpreted, and
resuming it is the runner's business. Contexts belong to an agent; a name is
unique per agent. They live in the data file, so backups include them.

A context is `{id, agent_id, name, status, created_by, created, updated,
last_used, last_run_id, instructions, instructions_version, instructions_by,
instructions_sent_version, instructions_approved, instructions_approved_by?,
restarts, restarted_at, created_by_rule, has_session, session_ref?}`. `status` is `active` or `archived`; `created_by`
and `instructions_by` are `{id, name, kind}` (`kind` is `human` or `agent`).
The `instructions` are text for the runs that use the context, at most 20000
characters; every edit that changes the text raises `instructions_version`
(the first version is 1) and records the author. `session_ref` may hold
secrets, so an agent's key never gets it (`has_session` says whether one is
held).

A person (owner or member) may always read and write contexts. An agent's key
may read only the contexts of its own registry entry and write them only when
that entry has `manage_contexts` (`403` otherwise, also for another agent's
contexts). A `single` agent holds at most one active context (`409`
otherwise). Creating, renaming, editing the instructions, resetting and
archiving each write an event (`agent_context.*`, entity kind `agent_context`)
in the transaction of the change; events carry lengths and versions, never the
instructions text or the session reference. A change that changes nothing
writes no event. All writes take a request id.

### `GET /api/v1/agents/{id}/contexts`

The agent's contexts by id; query `archived=true` includes archived ones.
`404` for an unknown agent, `403` for an agent's key reading another agent.

### `POST /api/v1/agents/{id}/contexts`

Body `{"name": "...", "instructions"?: "..."}`; `name` is 1-100 characters
without control characters. `201` with the context. `409` for a name the agent
already has (archived contexts keep theirs) or a second context of a `single`
agent, `422` for an invalid field, `403` without the right to write.

### `GET /api/v1/contexts/{id}`

One context. `404`, `403` as above.

### `PATCH /api/v1/contexts/{id}`

Body `{"name"?: "...", "instructions"?: "..."}`. `200` with the context. An
archived context can be renamed but not edited (`409`).

### `POST /api/v1/contexts/{id}/reset`

Drops the saved session so the next run starts fresh; the instructions and the
history stay. `200` with the context; nothing is written when there was no
session.

### `POST /api/v1/contexts/{id}/approve-instructions`

Owner or member only (an agent's key gets `403`). Body `{"version": n}`: the
version of the instructions the person read. Instructions an agent wrote are
not sent to a run until a person approves that version; instructions a person
wrote count as approved. `200` with the context (`instructions_approved`,
`instructions_approved_by`); `409` when the instructions are at another version
now or the context is archived. Approving what is already usable changes
nothing and writes no event. Event `agent_context.instructions_approved`
`{version, by}`.

### `POST /api/v1/contexts/{id}/archive`

Archives the context and drops its saved session. `200` with the context;
nothing is written when it was already archived.

### `DELETE /api/v1/contexts/{id}`

Deletes the context for good. Allowed only for an archived context or one no
run ever used (`409` otherwise), and refused with `409` while a run of it is
queued, starting or running. Same write rights as the other changes. `204`.
The runs that used it keep their history: their `context_id` becomes `null`
and `context_name` reads `deleted context <name>`. Event
`agent_context.deleted {agent_id, name}`.

### `GET /api/v1/agents/{id}/context-rules`

The agent's rules for choosing a context: `{rules: [{kind, value, context}],
default_context}`. `kind` is `label` (the issue has the label named `value`) or
`issue_type` (the issue has the type named `value`); names are compared without
regard to case. `context` is the NAME of the context the rule selects. Rules
are tried in order and the first match wins; `default_context` (a name, or
`null`) is used when none matches. Same read rights as the agent's contexts.

### `PUT /api/v1/agents/{id}/context-rules`

Replaces the whole list and the default: body `{"rules": [...],
"default_context"?: "..."}` (an absent or `null` default clears it), at most 50
rules, names 1-100 characters. `200` with the saved rules. Same write rights as
the agent's contexts (a person, or the agent itself with `manage_contexts`).
Writing what is already saved changes nothing and writes no event; a change
writes `agent.context_rules_changed {rules, default_context}` (entity kind
`agent`). Takes a request id. A rule may name a context that does not exist
yet (see below).

### Contexts in runs

The context of a run is chosen when the run is created, in this order:

1. **By hand.** The request that starts a run (`POST /api/v1/agents/{id}/runs`)
   names `context_id` (one of the agent's own, active contexts, else `404`,
   `422` or `409`) or `context_name` (not both; made when the agent has none of
   that name, `409` when it is archived). A person's choice wins over
   everything else.

The same request takes `fresh` (boolean, default `false`): `true` starts from
the base branch even when the card's earlier stopped run left work that would
be continued (see "Continuing earlier work" in [agents.md](agents.md)).
A run's JSON shows `continues_run` (the id of the run whose work it continues,
else `null`) and `continue_note` (what was carried over, or why it could not
be).
2. **A single-context agent** uses its only context without being told.
   Without one yet it is made on first need, named by the rule or default that
   would have matched, else `main`. A rule that names another context is noted
   in the reason and not followed.
3. **The first rule that matches** the issue (see `context-rules`).
4. **The agent's default context name.**
5. **No context**: the run starts cold.

A name from a rule or the default that does not exist is created on first use,
with empty instructions, marked `created_by_rule` and with an
`agent_context.created` event that has `by_rule: true`. A name that is
archived is not replaced by another context: the run is created `failed` with
the reason as its error (nothing starts) and the issue gets one comment from
the agent saying so. Assignments and mentions use the rules; only a person
starting a run by hand can pick.

The run records `context_id`, `context_name` and `context_reason` (`chosen by
hand`, `single-context agent`, `rule 2 (label "ui")`, `default context`; with
`; context created by the rule` when it was made). The run page and the issue's
run list show them. The exact first message the agent was sent is stored with
the run (`message` of `GET /runs/{id}`, owner and members only, never an
agent's key); anything shaped like an API key in it is stored as
`aur_[redacted]`.

- **Resume.** When the context has a saved session the run starts the agent
  program continuing it, and the first message says that earlier work in this
  context exists and that paths from earlier runs may be stale. The session
  reference is opaque to the server; the runner's provider for the agent
  program (today: `claude`, which needs `--output-format stream-json` in the
  agent's arguments so its session id is seen) passes it on and reads the
  session the program reports. The reference is saved on the context when the
  agent first reports it, not only at the end, and again when the run ends. A
  program without a provider runs without resuming.
- **A review starts fresh** and its session is not saved (see
  [agents.md](agents.md), "Reviews").
- **One run at a time per context.** A second run for a context that has a run
  starting or running is `queued`; `GET /queue` shows `waiting_on: "context"`
  and `reason: "context busy"`, and it starts when the first one ends.
- **A resume that fails.** When the agent program says the session is gone, or
  fails at once without ever reporting a session, the same run starts again
  without a session (once): the context's saved session is dropped,
  `restarts` and `restarted_at` on the context record it (event
  `agent_context.restarted {run_id}`), the run's `context_note` says so, its
  `context_resumed` is `false`, and the issue gets one comment from the run's
  agent.
- **A crash keeps the context.** The saved session is kept whatever happens to
  the run; a run interrupted by a crash is never started again by itself, and
  the next run a person or rule starts resumes the context.
- **Instructions.** The context's instructions are put in the first message
  when a session starts fresh and again on the first run after they changed
  (`instructions_sent_version` says which version went out), not for an
  unchanged resumed session, and only when they are approved (see above); when
  they are pending the run's `context_note` says they were skipped. A first
  message a person wrote is sent as written, without the instructions.
  The built-in template places the context text with the variables
  `context.name` (the first message names the context), `context.resumed` and
  `context.instructions`; a template that
  uses none of them gets the same text in front of the message.
- **Where the agent starts.** In the run's working copy. A run without one
  starts in a stable folder of the context, `<data folder>/contexts/<context
  id>` (never shared between contexts); `AURORA_CONTEXT_FOLDERS=0` turns that
  off (see `docs/operations.md`).

A run is `{..., context_id, context_resumed, context_note, context_reason,
context_name}`; they are `null` for a run without a context. A run in its team's
thread on the card (see "A thread per card and team" in
[agents.md](agents.md)) also has `thread_first_run`, the first run of that thread,
and `context_name` is `null` unless the card's area named it; `context_id` then
is not one of the agent's contexts. `thread_forked` is `true` when the run's
thread was forked from the team's base.

## Extensions

Out-of-process programs registered from a manifest, with their own key and
event cursor. The contract, the permission catalogue and the rules for authors
are in `docs/extensions.md`; this section is the endpoint reference.

An extension is `{id, name, user_id, version, api_version, description,
permissions, subscribes, enabled, created_by, created, updated,
key_last_used}`: never the key (its prefix is listed with the user's keys,
`GET /keys?user_id=<user_id>`). Registering, updating, switching on and off,
rotating and deleting are owner only (`403` otherwise); listing and reading are
open to people, not to agents or extensions. Changes take a request id.

A request made with an extension's key is limited to what its permissions
cover; anything else is `403` naming the missing permission. A disabled
extension's key is `401`. The user an extension acts as has kind `extension`.

### `POST /api/v1/extensions`

Registers an extension. Body: the manifest `{name, version, api_version,
description?, permissions, subscribes?}`. Query `start=latest` (default: the
feed begins at registration) or `start=beginning` (every event ever written).
`201` with the extension plus `key` (the only time it is shown; the response is
not cached and a repeated request id is answered without it) and `cursor`.
`422` for an invalid manifest (bad name or version, unsupported `api_version`,
unknown permission, a subscription the permissions do not cover), `409` for a
name that is taken. Writes `extension.registered`.

### `GET /api/v1/extensions`

All extensions by name.

### `GET /api/v1/extensions/permissions`

The permission catalogue `{api_version, supported_api_versions, permissions:
[{name, description}]}`.

### `GET /api/v1/extensions/{id}`

One extension. `404` if there is none.

### `PUT /api/v1/extensions/{id}`

Replaces the manifest. The `name` must stay; the `version` must change (`409`
otherwise). Key and cursor are kept; narrower permissions apply to the next
request. Writes `extension.updated` with the previous version.

### `POST /api/v1/extensions/{id}/disable`

The key stops working and the extension is sent nothing; the record and the
cursor stay. `200` with the extension. Writes `extension.disabled`; nothing if
it was already off.

### `POST /api/v1/extensions/{id}/enable`

Reverses disable. Writes `extension.enabled`; nothing if it was already on.

### `POST /api/v1/extensions/{id}/rotate-key`

A new key (`200`, shown once, same shape as a rotated user key); the old one
stops working with the commit. Writes `key.rotated`.

### `DELETE /api/v1/extensions/{id}`

Revokes the key, removes the cursor (so it no longer holds back event pruning),
frees the name. `204`. The user stays, switched off, because past events point
at it. Writes `extension.deleted`.

### `GET /api/v1/extensions/self`

For an extension's own key only (`403` for anybody else): `{extension, cursor,
api_version, supported_api_versions}`.

### `GET /api/v1/extensions/self/events`

The extension's feed: `{api_version, events, through, more, cursor}`. Query
`limit` (1-500, default 100) and `after` (read from that event id instead of
the stored cursor; does not move it). Needs `events.read`. Only the kinds the
extension may read and subscribed to are listed, each in the envelope `{id,
kind, time, actor: {id, name, kind} | null, subject: {kind, id}, project,
payload, api_version}`. Acknowledge `through` (see below). Delivery is at
least once.

### `POST /api/v1/extensions/self/ack`

Body `{"up_to": <id>}`: everything up to and including that event is done.
`200` with the cursor. An id at or behind the cursor changes nothing; one beyond
the newest event is `422`. Needs `events.read`.

## Automations

Rules that react to events inside the server: when an event happens, if the
condition holds, do the actions. The grammar, the loop rules and the firing log
are described in `docs/automations.md`; this section is the endpoint reference.
Owners and members manage rules. A registered agent gets `403` on every write
unless its registry entry has `manage_automations` (the owner sets it, default
off) and the project is on its list; an agent that is disabled has no such
right. An extension needs the `automations.manage` permission. Changes take a
request id. The same operations are MCP tools (`list_automations`,
`get_automation`, `create_automation`, `update_automation`, `enable_automation`,
`disable_automation`, `delete_automation`, `list_automation_firings`). Each rule
is stored as a workflow (see "Read and written as rules" in
`docs/workflows.md`), which people see on the project's Workflows page.

A rule is `{id, project, name, enabled, trigger: {event}, condition, actions,
created_by, created, updated, last_firing: {time, outcome} | null}`. A firing is
`{id, rule_id, rule_name, project, event_id, time, outcome, reason, actions,
depth}` with `outcome` one of `fired`, `refused` and `failed`.

### `GET /api/v1/projects/{key}/automations`

The rules of the project, oldest first.

### `POST /api/v1/projects/{key}/automations`

Body `{name, trigger: {event}, condition?, actions, enabled?}`; the actions
include `start_agent` (`{"kind": "start_agent", "agent": "name", "context":
"name"}`, `context` optional) and, for a rule on `initiative.completed` only,
`create_card` (`{"kind": "create_card", "title": "...", "column_id": n,
"type_id": n, "in_initiative": true}`; every action that needs a card must come
after it). `201` with the
rule. `422` with the reason when the trigger, the condition or an action is not
valid, when a rule has no actions or more than five, when an action needs a
card the rule does not have, or when the rule would trigger itself; `409` for a name that is already used in the project (ignoring
case). A new rule starts from the current end of the event log.

### `POST /api/v1/projects/{key}/automations/test`

The dry run: whether a rule would fire for an event, and which actions would
run. Changes nothing: no firing is logged, no event written, no agent started.
Body: exactly one of `rule` (a rule as in the create call, checked in full) and
`rule_id` (a saved rule), and exactly one of `event_id` (an event of this
project) and `issue` (a number: the issue as it is now, taken as if the rule's
trigger had just happened; it has no move and no run, so conditions on those
fields are false). `200` with `{trigger_matches, matches, actions, notes}`:
`matches` is true when the event has the rule's trigger and the condition holds,
`actions` then lists the actions in order (a comment also has `rendered`, the
text as it would be written), and `notes` says in words why a rule did not
match. `422` for a rule that would not be saved, or a body that names neither
or both of a pair; `404` for an unknown event, issue or rule. The same people
and agents that may manage rules may call it; an extension needs
`automations.manage`.

### `GET /api/v1/projects/{key}/automations/{id}`

One rule; `404` when it is not a rule of this project.

### `PATCH /api/v1/projects/{key}/automations/{id}`

Only the fields present change (`name`, `trigger`, `condition`, `actions`);
`condition: {}` clears the condition. The whole rule is checked again. `200`
with the rule.

### `DELETE /api/v1/projects/{key}/automations/{id}`

`204`. The rule's firings stay in the log.

### `POST /api/v1/projects/{key}/automations/{id}/enable`

Turns the rule on, starting from the current end of the event log: events that
happened while it was off are not replayed. `200` with the rule; nothing
changes (and no event is written) when it was on.

### `POST /api/v1/projects/{key}/automations/{id}/disable`

Turns the rule off. `200` with the rule.

### `GET /api/v1/projects/{key}/automation-firings`

Newest first. Query: `rule` (a rule id), `before` (a firing id, to page back),
`limit` (1-200, default 50).

## Agent workflows

Which agents of a project do what, and in which order. The definition, what is
refused and who may do what are in `docs/workflows.md`; this section is the
endpoint reference. A workflow is `{id, project, enabled, version, definition,
created_by, updated_by, created, updated, paused}`, where `paused` is `null` or
`{by, by_id, at, reason}` (`by` and `by_id` are null when the workflow
[paused itself](workflows.md#automatic-pauses)); `{name}` is its name, ignoring
case. Reading one workflow also gives `plan`, `{version, cards, validated}`,
when it names a [plan](workflows.md#the-plan); `validated` is `null` or
`{version, by, by_id, at}`.
Owners and members may call everything; a registered agent only with
`manage_workflows` and in its projects (else `403`, also for reading). Changes
take a request id. The MCP tools are `list_workflows`, `get_workflow`,
`list_workflow_activity`, `validate_workflow`, `create_workflow`,
`update_workflow`, `enable_workflow`, `disable_workflow`, `pause_workflow`,
`resume_workflow`, `delete_workflow`, `export_workflow_template` and
`import_workflow_template`.

All of these work however the server is set. The links of nodes act only on a
server started with `AURORA_WORKFLOW_ENGINE=1`;
[action blocks](workflows.md#action-blocks) act either way. What is still
missing is listed under [Known gaps](workflows.md#known-gaps).

### `GET /api/v1/projects/{key}/workflows/{name}/template`

The workflow as a [template](workflows.md#templates). Query: `name`, `version`,
`description`, each optional. Changes nothing. `422` when the workflow names
something a template cannot carry.

### `POST /api/v1/projects/{key}/workflow-templates/import`

Body `{template, roles, name?, plan_document?, update?}`, see
[Templates](workflows.md#templates); `template` is a file or `"starter"`. `201`
with `{workflow, template, template_version, created_agents, update}`. `200` when
the file is a newer version of a workflow's template: the
[update](workflows.md#updates) is offered, or applied when `update` is the
workflow version. `422` while a role has no agent, or when the file or the
resulting definition is refused; `403` for registering an agent without being the
owner; `409` for a name already used in the project, or an `update` that is no
longer the workflow's version.

### `GET /api/v1/projects/{key}/workflows`

The workflows of the project, oldest first.

### `POST /api/v1/projects/{key}/workflows`

Body `{definition}`. `201` with the workflow, off, at version 1. `422` with
every problem and its path when the definition is not valid; `409` for a name
already used in the project.

### `POST /api/v1/projects/{key}/workflows/validate`

Body `{definition}`. Saves nothing and takes no request id. `200` with `{valid,
problems: [{path, message}], definition}`; `definition` has the defaults filled
in, and is `null` when it could not be read.

### `POST /api/v1/projects/{key}/workflow-dry-run`

Read scope. What the [action blocks](workflows.md#dry-run) would do; changes
nothing and takes no request id. Body: exactly one of `workflow` (a saved name)
and `definition` (checked in full), exactly one of `event_id` (an event of this
project) and `issue` (a number), and optionally `link` (one block that has a
trigger). `200` with `{links: [{link, trigger_matches, matches, actions,
notes}], notes}`; each of `actions` is `{block, action, words, rendered?,
settle_seconds, requires_confirmation}`. `422` for a definition that would not
be saved, a `link` that is not such a block, or a body with neither or both of a
pair; `404` for an unknown workflow, link, event or issue. Who may call it is as
for `validate`; an extension needs `workflows.manage`.

### `GET /api/v1/projects/{key}/workflows/{name}`

One workflow; `404` when the project has none of that name.

### `GET /api/v1/projects/{key}/workflows/{name}/activity`

What the workflow's links did or wait to do, newest first. Query: `before` (a
firing id, to page back), `limit` (1-200, default 50). A list of `{id,
workflow, link, issue, action, state, reason, version, run_id, marker, created,
decided}`, one per firing:

- `state`: `pending` (waiting out the settle time), `waiting` (for a person's
  confirmation), `fired`, `skipped_stale` (the card or the workflow moved on),
  `refused`, `stopped_limit`, `rejected` (by a person) or `failed`; `reason`
  says why when it did not act.
- `workflow` is the name and `version` the version the firing was matched under;
  `action` says what the link does, in words. Further events that join a pending
  firing move `version` on but keep the name, so after a rename the old name can
  stand beside the new version.
- `run_id` is the run a `start_node` link started, else `null`. It is `null` for
  every other action, also when a `delegate` or a comment's mention started a
  run.
- `marker` is `open`, `dismissed` or `resolved` for a stop at a limit that
  marked the card, else `null`.
- `decided` is `null` while the firing is pending or waiting.

`404` when the project has no workflow of that name, so the activity of a
deleted workflow cannot be read here. Firings of a deleted card are gone.

### `PUT /api/v1/projects/{key}/workflows/{name}`

Body `{version, definition}`: replaces the definition (a new `name` renames it)
and raises the version. `409` when `version` is not the current one, `422` for
an invalid definition, `403` for an agent or extension while the workflow is on.
A definition equal to the saved one changes nothing.

### `DELETE /api/v1/projects/{key}/workflows/{name}`

`204`. `403` for an agent or extension while the workflow is on, `409` while it
is paused.

### `POST /api/v1/projects/{key}/workflows/{name}/enable`

A person only. Checks the definition again (`422`) and turns it on. `200` with
the workflow; nothing changes when it was on.

### `POST /api/v1/projects/{key}/workflows/{name}/disable`

Turns it off. `200` with the workflow. A pause stays.

### `POST /api/v1/projects/{key}/workflows/{name}/pause`

[Pauses](workflows.md#pausing) a workflow that is on. Body `{reason,
stop_runs?}`: `reason` is 1-500 characters; `stop_runs` (default `false`) also
cancels the workflow's runs that are starting or running, and is for a person
only (`403`). `200` with `{workflow, stopped_runs}`. A paused workflow keeps its
author, time and reason, except that a person pausing over an agent's pause takes
it over; `stop_runs` still applies. `409` when the workflow is off. Extensions
get `403`.

### `POST /api/v1/projects/{key}/workflows/{name}/resume`

Ends the pause. No body. `200` with `{workflow, held, held_runs, changes,
omitted_changes}`: `held` lists the pending firings, in the shape of the
activity, and `held_runs` the ids of the queued runs, as they were when the pause
ended. `changes` lists what changed on the project's board, and in the plan
document, since the pause began: `{event_id, kind, issue, by, at}`, oldest first,
`issue` null for the document; at most the newest 200, `omitted_changes` counting
the rest. All are empty or 0, and nothing changes, when the workflow was not
paused. An agent gets `403` unless an agent made the pause: only a person may end
a person's or an automatic one. Extensions get `403`.

### `POST /api/v1/projects/{key}/workflows/{name}/plan/accept`

A person accepts the [plan](workflows.md#the-plan) as validated. Body
`{version}`, the `plan.version` they read. `200` with the workflow, `plan`
included; nothing changes when that version was already validated. `409` when the
workflow names no plan or the plan has changed since that version, `403` for
agents and extensions. There is no MCP tool for it.

### `POST /api/v1/projects/{key}/workflows/firings/{id}/confirm`

A person lets a link that [waits for confirmation](workflows.md#confirmation)
act. The firing becomes `pending`, and the engine acts unless the card has
changed since the matched event. `200` with `{id, workflow, link, issue, action,
state, reason}`; `403` for an agent or an extension, `404` for a firing that is
not this project's, `409` when it is not waiting. It takes a request id.

### `POST /api/v1/projects/{key}/workflows/firings/{id}/reject`

The same, ending the firing as `rejected`: nothing is done.

### `POST /api/v1/projects/{key}/workflows/firings/{id}/dismiss`

A person takes down the marker of a link
[stopped at a limit](workflows.md#waiting-for-a-person). The firing stays
`stopped_limit` and is not retried. `200` with `{id, workflow, link, issue,
action, state, reason}`; `403` for an agent or an extension, `404` for a firing
that is not this project's, `409` when it has no open marker. It takes a request
id. `workflow.dismissed` is followed by a `gate.overridden` event on the card
(the [limit gate's override](gates.md#overrides), with the person and the
reason) and by the firing's `gate.decided` event when its stop was recorded as
a decision.

## Webhooks

A webhook sends the events of one project to a URL, signed, with retries and a
log of every try. What is sent, how a receiver checks it and how retries work
are in `docs/webhooks.md`; this section is the endpoint reference. The owner
manages webhooks; members read them and their delivery log; a registered agent
gets `403` on every call. An extension needs the `webhooks.manage` permission
and may then do everything the owner may. Changes take a request id.

A webhook is `{id, project, name, url, kinds, enabled, disabled_reason,
consecutive_failures, created_by, created, updated, pending, last_attempt}`:
`kinds` are the event kinds it is sent (`issue.moved`) or families (`issue.*`),
`disabled_reason` says why the server switched it off, `pending` counts
deliveries still waiting and `last_attempt` is the time of the newest try. The
secret is never part of it. A delivery is `{id, webhook_id, event_id, kind,
state, attempts, next_attempt, created, finished, last: {time, outcome, status}
| null}` with `state` one of `pending`, `delivered` and `failed`; one delivery
read adds `attempt_log`, the tries `{attempt, time, outcome, status,
duration_ms, response, error}` with `outcome` one of `ok`, `failed` and
`refused`.

### `GET /api/v1/projects/{key}/webhooks`

The webhooks of the project, oldest first.

### `POST /api/v1/projects/{key}/webhooks`

Body `{name, url, kinds, enabled?}`. `url` must be `https` (plain `http` only
for hosts the owner allowed with `--webhook-allow-host`, or everywhere when the
server runs with `--allow-insecure-webhooks`), without credentials or a
fragment, at most 2048 characters. `localhost` and literal non-public addresses
are refused (`422`) unless allowed the same way. `kinds` must name at least one event kind or family that
extensions may read (`docs/extensions.md`); users, keys, agents, backups,
automations and webhooks are never sent. `201` with the webhook and `secret`,
the signing secret, **shown only in this answer** (the answer is not cached; a
repeat with the same request id answers with `secret: null`). `422` with the
reason for a bad body, `409` for a name that is already used in the project
(ignoring case). A new webhook starts from the current end of the event log.

### `GET /api/v1/projects/{key}/webhooks/{id}`

One webhook; `404` when it is not a webhook of this project.

### `PATCH /api/v1/projects/{key}/webhooks/{id}`

Only the fields present change (`name`, `url`, `kinds`); the same rules as
creating. `200` with the webhook; nothing changes, and no event is written,
when the body changes nothing.

### `DELETE /api/v1/projects/{key}/webhooks/{id}`

`204`. Removes the webhook, its secret, its cursor and its whole delivery log.
`409`, naming them, while [workflows](workflows.md#sending-a-webhook) send to
it; `?force=true` removes it all the same, and their send blocks are then
refused until a webhook of that name exists again.

### `POST /api/v1/projects/{key}/webhooks/{id}/enable`

Turns the webhook on, clears its failure count and the reason it was switched
off, and starts from the current end of the event log: events that happened
while it was off are not sent. `200` with the webhook; nothing changes when it
was on.

### `POST /api/v1/projects/{key}/webhooks/{id}/disable`

Turns the webhook off: no new deliveries are made and waiting ones are not sent
until it is on again (they are given up after their time limit). `200`.

### `POST /api/v1/projects/{key}/webhooks/{id}/rotate-secret`

Makes a new secret and answers `200` with the webhook and `secret`, shown only
here. The old secret stops being used with the commit.

### `POST /api/v1/projects/{key}/webhooks/{id}/ping`

Writes a `webhook.ping` event and sends it to the URL even if the webhook is
off, to check the URL, the secret and the receiver's check. `202` with the
delivery; read its log to see the result.

### `GET /api/v1/projects/{key}/webhooks/{id}/deliveries`

The deliveries of the webhook, newest first. Query: `state` (`pending`,
`delivered` or `failed`), `before` (a delivery id, to page back), `limit`
(1-200, default 50).

### `GET /api/v1/projects/{key}/webhooks/{id}/deliveries/{delivery}`

One delivery with every try made for it.

### `POST /api/v1/projects/{key}/webhooks/{id}/deliveries/{delivery}/redeliver`

Sends a delivery again, under the same delivery id, with a new try at once and
a fresh budget of tries. `202` with the delivery; `409` while it is still
waiting to be sent (it is tried again by itself).

## Dashboards

A dashboard is a JSON definition, a title and a list of widgets (counts,
charts, tables) with queries over issues and runs; the server evaluates it
when it is read. The format, the fields, the metrics and how a bad definition
shows are in `docs/dashboards.md`; this section is the endpoint reference.
Owners and members save, replace and delete dashboards. An extension needs the
`dashboards.manage` permission and then changes only the dashboards it
shipped itself (its own are deleted with it); any other agent gets `403` when
it tries to change one. Everyone with a key may read a dashboard and its
data: the widgets only count what the key's projects allow. Changes take a
request id. A dashboard is `{id, name, title, description, widgets,
extension, created, updated, definition}`; `widgets` is how many, `extension`
is the extension that shipped it (`null` for one a person made) and
`definition` is the JSON as it was saved. The built-in `GET /dashboard` of live
runs is separate.

### `GET /api/v1/dashboards`

Read scope. Every dashboard by title, without definitions:
`[{id, name, title, description, widgets, extension, updated}]`.

### `POST /api/v1/dashboards`

Write scope. The body is the definition, `{"name", "title", "description"?,
"widgets": [...]}`. `201` with the dashboard. `422` when the definition has
problems: the message names every one with where it is (for example
`widgets[2].where[0].field: unknown field ...`); `409` when the name is taken
or there are 200 dashboards already.

### `POST /api/v1/dashboards/validate`

Read scope. The dry run: the same check as saving, nothing is saved, and no
request id is needed. Always `200` with `{"valid": bool, "errors": [text]}`.

### `GET /api/v1/dashboards/{name}`

Read scope. One dashboard with its definition. `404` if there is none.

### `PUT /api/v1/dashboards/{name}`

Write scope. Replaces the definition. The `name` in the body must be the
dashboard's own: to rename, save a new one and delete the old (`422`
otherwise). Saving what is already saved changes nothing. `200` with the
dashboard; `403` for an extension that did not ship it.

### `DELETE /api/v1/dashboards/{name}`

Write scope. Deletes the dashboard. `204`; `403` for an extension that did not
ship it.

### `GET /api/v1/dashboards/{name}/data`

Read scope. Evaluates the dashboard now: `{name, title, description,
extension, now, widgets: [...]}`. Each widget is `{title, type, width, source,
data}` or `{title, type, width, source, error}`: a widget that cannot be
evaluated carries its own `error` and the others are still there. `data` is
`{metric, unit, value, rows, reported}` for a count (`value` is `null`, "not
reported", when no row reported the number), `{metric, unit, group_by, points:
[{label, start?, value}], truncated}` for a chart and `{columns: [{name,
kind}], rows}` for a table. A stored definition that no longer parses answers
`200` with `error` set and no widgets. A key restricted to some projects sees
only those.

## Runs

A run is one launch of an agent's command for one issue. The server starts it
when an issue is assigned to the agent's user or the agent is mentioned in a
comment (when `on_assign` / `on_mention` allow it and the agent is enabled and
may use the project), or when the owner or a member starts one by hand. The
command runs as a plain child process: the first message goes to its standard
input (or into a `{prompt}` argument), `{issue}`, `{run_id}` and `{mcp_config}`
are substituted in the arguments (as is an argument that is exactly `{workdir}`,
the working copy), and the environment carries
`AURORA_URL`, `AURORA_MCP_URL`, `AURORA_API_KEY` (a write key made for this run
only), `AURORA_RUN_ID`, `AURORA_ISSUE`, `AURORA_PROJECT` and `AURORA_TRIGGER`, plus
`AURORA_WORKDIR` (the folder the process starts in) and, for a run with a
working copy of its own, `AURORA_BRANCH`.
The key is revoked in the transaction that records the end of the run.
Standard output and error are read as they arrive and kept as the run's
**transcript** (see below); the last 64 KiB are also kept on the run itself as
`output_tail`; the exit status is the result. There is at most one active run
(`queued`, `starting` or `running`) per issue; a trigger that arrives meanwhile
is dropped.

**Cost and time.** Every run has `duration_ms`, measured by the runner from
the start of the process to the end of the run (`null` for a run that never
started). The agent may also report usage on its standard output; the runner
reads JSON lines that are objects with `"type": "result"` or a top-level
`total_cost_usd` (Claude Code's `stream-json` ends with such a line):
`total_cost_usd`, `duration_ms` and `usage` with `input_tokens`,
`output_tokens`, `cache_creation_input_tokens` and `cache_read_input_tokens`.
The latest report wins (reports are running totals, nothing is added up) and
every field is optional. The run then has `cost_micros` (millionths of a US
dollar), `input_tokens` (all input tokens, cached ones included),
`output_tokens` and `reported_duration_ms`. **An agent that reports nothing
leaves them `null`: "not reported", never 0.** They are written in the
transaction that ends the run (and shown in `run.finished`) as absolute
values, so a repeated report cannot count twice. See `GET /usage` for the sums.

**Budget.** An agent may have `max_run_seconds` (1-86400) and `max_cost_micros`
(a positive number of millionths of a dollar); `null` is no limit. When a run
is over one of them the runner stops its process tree the way a cancel does and
the run ends `canceled` with `budget_stop` set to `duration` or `cost`, an
`error` that says so, and `budget_stop: {limit, max, observed}` in the
`run.finished` event. It is not `failed`, and no person is its actor. The
duration limit counts from the start of the process and needs nothing from the
agent (it is not the timeout, which fails the run). **The cost limit can only
act on a cost the agent reports while it runs** (a line with `total_cost_usd`,
see above): an agent that reports its cost only in its last line, or not at
all, is not stopped by it; the cost is just recorded afterwards.

**Usage limit of the model provider.** A run whose process failed after the
provider said its usage limit (a rate limit, or a window limit such as the
5-hour one) was reached is its own end: the run ends `canceled` (never
`failed`, so it does not count as a failure of the card), `limit_hit` is
`true`, `error` says so and `limit_reset_at` holds the reset time in
milliseconds when the provider gave one (`null` otherwise). It is recognised
from the agent's output: a JSON line that is an error (`is_error: true` or an
`error` field) and names a limit, with the reset time after a `|` (Claude
Code's `...usage limit reached|1760000000`) or in `resetsAt`/`reset_at`, or a
plain line naming a limit; it must be among the last 30 lines printed and the
process must have failed. A successful run is never a limit hit. The
`run.finished` event then also has `limit_hit: {reset_at}`, and in the same
transaction a `run.limit_hit` event `{agent_id, issue_id, reset_at, at}` is
written, which automations can use to hold off delegating to that agent until
`reset_at`. A consumer may see an event twice and must tolerate that.

**Limits and the queue.** At most `AURORA_MAX_RUNS` (`--max-runs`, 1 to 64,
default 4) runs are `starting` or `running` at the same time, all agents
together, and at most the agent's `max_concurrent` (1 to 16, default 1) per
agent. A run that would pass either limit is created `queued` instead (the
decision is made in the same transaction as the creation, so two triggers can
never both pass a limit). A queued run is only an intent: it records who or what
asked for it (the reason, the event, the person, the comment, the manual
`message` and `base_branch`) and has **no process, key, working copy or
transcript**; its first message is written when it starts, so it sees the issue
as it is then. The scheduler promotes queued runs oldest first (`queued_at`,
then id) whenever a run ends or a limit changes, at the latest 5 seconds later;
an agent that is at its own limit is skipped and does not hold other agents'
runs back. Before a queued run starts it is checked again: when its agent was
disabled (or its user), lost access to the project, or the issue was archived,
the run ends `canceled` with the reason in `error` (`agent disabled`, `agent
user disabled`, `agent no longer has access to project KEY`, `issue archived`)
instead of starting. If `AURORA_MAX_QUEUE_WAIT_SECS` is set above 0, a queued
run that has waited that long ends `canceled` with `queue wait exceeded`; the
default is no limit (time spent waiting for blockers does not count, and such
runs do not fill the agent's queue), and the time a run waits never counts against its
timeout, which starts when the process does. An agent may have at most
`AURORA_MAX_QUEUED_PER_AGENT` queued runs (default 20, 0 to 1000); a trigger
beyond that is dropped and counted (`queue_full_drops` in `GET /queue`, and a
warning in the log), and a manual start answers `409` with `queue full`. Queued
runs survive a restart and are promoted as the limits allow, whereas a run that
was `starting` or `running` when the server died is marked `interrupted` at the
next start. A canceled run frees its slot as soon as the cancel commits, while
its process tree may take a few seconds to go.

**A working copy per run.** When the project has a `repo_path` and the agent has
no `work_dir` of its own, every run works in its own git worktree, so two
writing agents never touch the same files. The worktree is made from the base
branch (the project's `base_branch`, or the `base_branch` given when a person
starts the run) at `<data>/worktrees/<run id>` on a new branch
`aurora/<KEY>-<n>-run<id>` (letters, digits, `-` and `_` only; at most 100
characters). The process starts in it, and the prompt's `workdir` and
`run.branch` name it. An agent with an explicit `work_dir` gets no isolation
(`worktree_state` `none`), and neither does a project without a repository: both
behave exactly as before. If the worktree cannot be made, the run fails with
`could not create worktree: <reason>` and nothing is left behind.

When the run ends, however it ends (success, failure, timeout, cancel, shutdown),
the worktree is inspected: it **has changes** when `git status` lists any file
(untracked ones included) or its `HEAD` is not the commit it started from. A
worktree without changes is removed together with its branch (`removed`). One
with changes is never deleted: it stays, with its branch, for a person to look at
(`kept`). When the server cannot tell (git failed, a crash), it is kept too, with
a `worktree_note`. Cleanup problems never fail a run.

**The transcript.** Everything the process printed is appended, as it arrives, to
an append-only file `<data>/transcripts/<run id>.log` (not to the database: it is
large and changes all the time), standard output and standard error merged in the
order they were read, each piece tagged with its stream. The file holds one JSON
object per line, `{"t": ms since the process started, "s": "o" | "e" | "x", "d":
"text"}`: `o` is standard output, `e` standard error, `x` a note written by
Aurora itself and not output of the process (`run canceled`, `run timed out`,
`server stopped`, `process exited with code 3`, `transcript truncated at N
bytes`). A line of output is one frame including its line ending; a longer line
is cut into frames of at most 8 KiB. Bytes that are not valid UTF-8 are replaced
by U+FFFD. Batches are appended at least every 250 ms or 8 KiB, so a crash loses
at most the last batch; the file is synced once when the run ends. It is capped
(default 8 MiB, `AURORA_TRANSCRIPT_MAX_BYTES` or `--transcript-max-bytes`, 1024 to
1 GiB): at the cap one `x` frame says so and nothing more is written, while the
process keeps running and its output tail is still recorded. Before it is written
the text has the run's own API key replaced by `[key]` and the project's
repository path (either slash spelling) by `the repository`; this is exact-match,
best effort (a secret split across a flush of a line that stays unterminated for
more than 250 ms, or across a 64 KiB line, is not found). Every end the server is
alive to see (cancel, timeout, shutdown, a failing exit) ends the file with an
`x` frame; a successful exit has none, and a crash leaves no marker (the run is
`interrupted` at the next start, and the file is left as it is: readable up to
its last complete line). Transcripts are not deleted by Aurora (there is no
retention for them yet) and belong in backups of the data folder. They are not exposed
through MCP: an agent could read another run's output.

A run is `{id, agent_id, agent, project, issue, issue_number, reason, status,
trigger_event_id, pid, template_source, template_id, edited, exit_code, error,
output_truncated, started, finished, created, created_by, worktree_state,
worktree_path, branch, base_ref, base_commit, has_changes, changed_files, ahead,
worktree_note, transcript_bytes, transcript_truncated, queued_at,
queue_position, reaped}`. `reaped` is what start-up found of the process
of a run it marked `interrupted` (`killed leftover process <pid>`, `process
already gone`, `pid reused, left alone`, `pid unknown`); null for every other
run, and hidden from an agent's key. When start-up interrupts a run it also
comments on the issue (as the run's agent, prefixed `[Aurora]`, no paths) and
moves a card that is still in a `started` column to the first `unstarted` one.
`queued_at` is when the run was queued (kept after it
started; null for a run that started at once) and `queue_position` its 1-based
place among all queued runs, oldest first (null unless the run is `queued`;
computed when read, so it moves up as runs ahead of it start or are canceled).
`transcript_bytes` is
the size of the transcript file when the run ended (0 until then, and after a
crash); `transcript_truncated` says the cap was reached. `worktree_state` is `none`, `created` (made, not yet settled),
`removed` or `kept`; `base_ref` is the branch it started from and `base_commit`
its commit at that moment; `changed_files` counts files `git status` lists and
`ahead` the commits on the run's branch beyond `base_commit`. A registered
agent's key sees `branch` and the state but not `worktree_path` or
`worktree_note`. `reason` is
`assigned`, `mentioned`, `manual` or `schedule`; `status` is `queued`,
`starting`, `running`, `succeeded`, `failed`, `interrupted` or `canceled`.
**`interrupted` is what a crash or a stop of the server leaves behind** for a run
that was active (`starting` or `running`; error `server restarted` or `server
stopped`); it is a distinct final status from `failed`, which means the process
ran (or could not start) and went wrong, and it is the outcome a crash has: no
active run survives a restart. Times are
milliseconds since the epoch. The detail of a run adds `message` (the exact
first message) and `output_tail`; both can hold secrets, so only the owner and
members get them. A registered agent's key sees the runs of its allowed
projects without `message` and `output_tail`.

Events: `run.created`, `run.promoted`, `run.started` and `run.finished` carry no
message and no output; there is no event per chunk of output. `run.created` also
has `branch`, `worktree_state` and `queued` (true when the run waits; its
`branch` is then null), `run.promoted` (`queued` to `starting`, written in the
transaction that mints the key and plans the working copy) has `branch` and
`worktree_state`, and `run.finished` has `worktree_state`,
`has_changes` and, when the runner finished the file itself, `transcript_bytes`
(absent for a cancel by a person: it is committed before the process is stopped,
and the size is recorded on the run a moment later); no folder is ever in an
event. A cancel finishes the run before its process is stopped; the worktree and
the transcript size are settled moments later, without another event, and the
run then says `removed` or `kept`. The cancel request waits for that (see
below), so the run it returns is normally the settled one.

Every run has `workflow_step`: `null`, or for a run of an
[agent workflow](#agent-workflows), `{workflow_id, workflow, version, node,
link, round}`, plus `plan_version` when there is one. `workflow` is the name now (`null` once the workflow
is deleted); `version` is the workflow's version when the link acted; `round`
counts the links of the workflow followed to get there, this one included.
`plan_version` is the validated
[plan](workflows.md#the-validator) version when the run was started;
for the validator's run, which has an empty `link` and round 0, it is the version
it checks. A run that
such a run set off by a mention or assignment, or that an automation started in
answer to it, is a run of the workflow too, with the same node, link and round.

### Run outcomes

A finished run also has `outcome`, `outcome_reason` (a short fixed label) and
`outcome_detail`; all three are null while it is queued or active. The outcome
is written once, by the transaction that ends the run. The names are stable:

| outcome | status | meaning |
|---|---|---|
| `success` | `succeeded` | exit code 0 and nothing asked |
| `needs_person` | `succeeded` | exit code 0, but the agent asked a question or was refused an action |
| `failed` | `failed` | the process failed, timed out or could not be started |
| `interrupted` | `interrupted` | the server stopped or crashed |
| `canceled` | `canceled` | canceled |
| `stopped_by_budget` | `canceled` | a cost or time budget stopped it |
| `limit_reached` | `canceled` | the model provider's usage limit |

Runs that ended before outcomes existed were classified from their status,
`limit_hit` and `budget_stop`; none of them is `needs_person`.

`outcome_detail` holds only what applies: `question`; `refused` (at most 20
`{tool, target}`); `reset_at`; `budget` (`{limit, max, observed}`);
`plan_verdict` (`ok` or `needs_replan`, the latter with `plan_reasons`) when the
last line of the answer was a
[plan verdict](workflows.md#the-validator); and for a run whose working copy was
inspected, `uncommitted` (true when changes were
left outside a commit) and `repo`: `before` (`head`, `branch`) and `after`
(`head`, `branch`, `head_moved`, `commit_count`, `last_commit`,
`last_subject`, `uncommitted` (at most 200 paths), `uncommitted_count`,
`uncommitted_cut`, `untracked_count`). For a run a person canceled, `repo` is
added a moment after the run ends.

`run.finished` carries `outcome`, `outcome_reason` and `evidence`
(`head_moved`, `commit`, `uncommitted_count`, `refused_count`; the first three
null when the working copy was not inspected), never paths or the agent's words.

### `GET /api/v1/notifications`

The caller's own notifications: `{"unread": n, "notifications": [{id, kind,
run_id, firing_id, issue, outcome, reason, created, read_at}]}`, newest first,
at most 100. One is made for every enabled owner and member when a run ends
`needs_person`, `limit_reached`, `failed`, `interrupted` or
`stopped_by_budget` (`kind` is that outcome, with `run_id`), when
a workflow link waits for confirmation (`kind` is `confirmation`), when one
stops at a limit and marks its card (`kind` is `workflow_limit`), when a
workflow pauses itself (`kind` is `workflow_paused`) and when a card [waits too
long for triage](#cards-that-wait-too-long) (`kind` is `triage_stuck`), and about
an open [removal request](#removal-gate) (`kind` is `removal_reminder`, with the
words in `reason`), and about an [idea](#ideas) with new questions (`kind` is
`idea_questions`) or one whose planning reached its round limit (`kind` is
`idea_breakdown`), both with an empty `issue` and the idea named in `reason`,
and for the members of a human team a comment mentions (`kind` is `mention`,
with the words in `reason`). All
but
the run kinds have a null `run_id` and `outcome`. `confirmation` and
`workflow_limit` have a `firing_id` and a `reason` that says whether the link or
marker still waits. A pause has a null `firing_id`, the words of the pause as its
`reason`, and an `issue` that is empty when no card set it off. A waiting card
has a null `firing_id` and says in its `reason` how long it may wait. Agents get
none.

### `POST /api/v1/notifications/read`

Body `{"up_to": id}`: marks the caller's unread notifications up to that id as
read and answers `{"marked": n}`. It takes a request id.

### `POST /api/v1/agents/{id}/runs`

Owner or member (an agent's key gets `403`). Body `{"issue": "KEY-12",
"message"?: "...", "trigger_comment_id"?: n, "base_branch"?: "name",
"context_id"?: n}`; `context_id` names the agent context the run continues (see
Contexts in runs).
`message` replaces the rendered first message and is sent verbatim.
`base_branch` starts this run's worktree from another branch of the project's
repository; `422` when it does not exist, or when the run gets no working copy
(no repository, or the agent has a `work_dir`). `201` with the run detail; when a
limit is reached the run in it is `queued` (still `201`: read `status`), and
`queue_position` says where. `404` for an unknown agent, `422` for a malformed or
unknown issue, a disabled agent or user, or a project the agent may not use, `409`
when the issue already has an active (queued included) run or the agent's queue is
full, `503` when this server has no runner. It takes a request id: a
repeat returns the recorded response and starts no second process.

### `GET /api/v1/runs`

Query: `issue` (`KEY-12`), `agent` (id), `status` (`queued`, `starting`,
`running`, `succeeded`, `failed`, `interrupted` or `canceled`), `outcome` (a
name from the outcome table below; `422` for another), `has_changes` (`true` lists
runs whose working copy has changes, `false` the others), `limit` (default 50,
max 200), `offset`. Newest first, as an array of runs (no message or output). Only
runs of projects the key may use are listed; asking for another project's issue
is `403`. `422` for a malformed `issue`, an unknown `status` or a `has_changes`
that is not `true` or `false`.

### `GET /api/v1/runs/{id}`

The run: the detail for owners and members, the plain run for an agent's key.
`404`, or `403` for a project the key may not use.

### `POST /api/v1/runs/{id}/cancel`

Owner or member (an agent's key gets `403`). The run becomes `canceled` and its
key is revoked in this request's transaction, which also records the request id.
A run a remote worker holds is the exception: it is marked `cancel_requested`
(event `run.cancel_requested`), the worker's next poll lists it under `cancel`,
and the run ends when the worker reports it (or `canceled` when its lease runs
out first). The answer is then the run, still active, at once.
A `queued` run has no process: it is `canceled` at once (event `run.finished`
with status `canceled`) and the request answers without waiting, with the run
(no key to revoke, no transcript).
The process tree is stopped right after the commit (`taskkill /T /F` on Windows,
the process group elsewhere), the transcript gets its `run canceled` frame and
the working copy is settled. The request waits for that, at most 25 seconds, and
answers `200` with the run as it is then (the detail, as `GET /runs/{id}` gives
an owner; `worktree_state` is normally already `removed` or `kept`). If the
runner does not settle in time the answer is the run as committed (its
`worktree_state` may still say `created`, and `transcript_bytes` 0); a later
`GET` shows the settled run. `409` when the run already finished, `404`, `503`
without a runner. It takes a request id; a repeat returns the response recorded
with the change (the run as committed, with the `Idempotent-Replay` header) and
stops nothing a second time.

### `GET /api/v1/runs/{id}/blocks`

Why the run has not started: the blocks the execution gates hold on starting
it now, in the shape of `GET /projects/{key}/issues/{number}/blocks` with
`run_id` set. A run that is not `queued` has none. `404`, or `403` for a
project the key may not use.

### `GET /api/v1/runs/{id}/transcript`

Owner or member only: the output can hold secrets, so a registered agent's key
gets `403` even for a run of its own project (the same rule as `output_tail`).
Query `after` (a byte offset into the transcript file, default 0) and `limit`
(about how many bytes of lines to return: default 65536, at most 262144; a line
longer than that is still returned whole). `200` with `{"entries": [{"t", "s",
"d"}, ...], "next": n, "done": bool, "truncated": bool, "status": "running"}`.
Only whole lines are returned, so a reader that overlaps the writer never gets a
torn line, and `next` is the offset to pass as `after` the next time: poll with
`after=next` (every second while `done` is false). A line that a crash left half
written at the end of the file is never returned and is not an error; a complete
line that is not a valid frame is skipped. `done` is true only when the run has
finished, the runner has finished writing the file (after a cancel that is a
moment after the run says `canceled`) and this answer reached the end of the
file. `truncated` is true once the size cap was hit. A running run that has not
printed anything yet answers `200` with no entries; `404` for an unknown run, or
a finished run that never had a transcript (it failed before its process
started). The answer is `no-store`.

With `view=session` the answer also has `items`: the same lines read as the
JSON lines of a coding agent (`stream-json`), each with a `kind`:

| `kind` | Fields |
|---|---|
| `prompt` | `text`: a message to the agent. The first item of the first page (`after` 0) is the run's first message, which is not in the transcript. |
| `agent` | `html` (safe markdown) or `text` when too long to render. |
| `thinking` | `text`. |
| `tool` | `id`, `name` (the tool's own name, for a tooltip), `display` (how it reads: `aurora · get_issue` for the MCP tool `mcp__aurora__get_issue`), `class` (`shell`, `read`, `edit`, `write`, `search`, `web`, `agent`, `mcp` or `tool`), `summary` (what the call does, as a sentence: `Read issue AUR-1`, `Ran cargo test`, `Searched for “foo”`), `target` (the command, file or address, one line), and when they apply `fields` (the other top-level inputs as `[{key, value}]`, values flat text, nested data as a count such as `3 items`), `body` (a command, or the text a write puts in a file), `old` and `new` (an edit). |
| `todos` | `id`, `todos`: `[{text, status}]` with `status` `pending`, `in_progress` or `completed`. The agent's task list (`TodoWrite`, or a plan update); a later item replaces the earlier. Its result is not an item of interest. |
| `result` | `id` (that of its `tool` or `todos` item, possibly on another page), `text` (plain text only), `error`, and when they apply `fields` (`[{key, value}]` for a result that was a JSON object), `table` (`{columns, rows, more}` for a result that was a list of records: the first rows, and `more` the number left out) and `summary` (a short phrase worked out by the server, such as `12 matches`). |
| `record` | `fields`, `table`: a line of the transcript that was a JSON object or list, as its top-level fields or a table. |
| `start` | `model`, `cwd`: the session's first line. |
| `hook` | `id`, `event`, `name`, `finished` (false for the start line), `ok`, `output`: a hook of the agent program. |
| `status` | `label`, `text`: any other system line. |
| `other` | `label`, `text`: a line or block of a type not known here, with its type and the first text field it holds, never the whole line. |
| `final` | `ok`, `outcome`, `facts` (`[name, value]` pairs: duration, turns, tokens, cost), `text`. |
| `denial` | `tool`, `target`: a refused action, from the result line or a `permission_denied` line. |
| `limit` | `text`: a usage limit notice. |
| `note` | `label`, `text` (always empty): bookkeeping not worth a line (partial output, a limit that was allowed). |
| `plain` | `stream` (`o`, `e` or `x`), `text`: anything that is not JSON, or a JSON line of no usable shape. |

Only an agent item's `html` is markup, made by the safe markdown renderer; every
other field is untrusted plain text. A JSON line that is not complete yet is left
for the next page, so `next` may stop before it. Earlier versions had `note`
items that carried the whole line and showed `user` text as a note; the whole
line is no longer sent, and a text message to the agent is a `prompt`.

**No item holds JSON text.** The server reads the JSON of the agent program and
sends what it says in words and plain fields, so a page never has to parse text
it was given: structured results arrive as `fields` and `table`, nested values
as counts (`3 items`, `2 fields`), and a line that was a JSON object or list as
a `record`. Only the raw frames (`entries`, `transcript.txt`) still contain the
program's own lines.

**Changes since the first version of `view=session`** (all inside `items`, the
frames and the rest of the answer are unchanged): `tool` lost `input` (the
input as pretty JSON), which a reader should replace by `summary` and `fields`;
`tool` gained `display`, `summary` and `fields`; `result` gained `fields`,
`table` and `summary`; the `record` item is new. Every other field and kind is
as before, and a reader that ignores fields it does not know keeps working,
except that it no longer receives `input`.

### `GET /api/v1/runs/{id}/transcript.txt`

Same access. The whole transcript as `text/plain; charset=utf-8`: the output of
both streams concatenated in order (stderr is not marked), with each note of
Aurora's own as a line `[aurora: run canceled]`. With `?download=1` the answer
also has `Content-Disposition: attachment; filename="run-<id>.txt"`. `404` as
above (a running run without output gives an empty text). The text is built in
memory, so it is bounded by the transcript's size cap.

### `GET /api/v1/queue`

Read scope. The run queue and the limits: `{"running": n, "limit": n, "queued":
[{"run_id", "agent_id", "agent", "project", "issue", "queued_at", "position",
"waiting_on", "reason"}], "queue_full_drops": n}`. `running` is the number of runs
`starting` or `running`, `limit` the overall limit (`AURORA_MAX_RUNS`). `queued`
is oldest first; `position` is the 1-based place among all queued runs and
`waiting_on` is `cycle` when the project starts only cards of its open cycle and
this card is not in it, else `blocked` when the card's blockers are not done (`reason` is
`blocked by DEMO-n`; see `docs/gates.md`), else `context` when another run of the run's agent context is going
(`reason` is then `context busy`), else `area` when it touches the same code as
an active run or an older queued run of the same repository (`reason` is
`touches the same code as DEMO-n`; `POST /runs/{id}/override-hold` releases it),
else `agent` when the run's agent is at its
own `max_concurrent`, else `worker` when the agent is placed on a worker and no
worker takes it now (`reason` says why: `no online worker with claude`, `every
online worker with claude is paused`, `all workers with claude are busy`,
`its context's session is on worker PC, which is offline`, ...), else `global`
(the overall limit, or an older run that goes first).
`queue_full_drops` counts triggers dropped since the server started because
their agent's queue was full (it restarts at 0). Query `agent` (id) narrows
`queued` and `running` to one agent (`404` for an unknown agent). A registered
agent's key sees only the entries of its allowed projects, and `running` counts
only runs of those projects; `limit` and `queue_full_drops` are server-wide.
`401` without a key, `503` when this server has no runner.

### `GET /api/v1/usage`

Read scope. What runs cost and how long they took, summed over the runs that
**finished** on the UTC days `from` to `to` (both `YYYY-MM-DD`, inclusive;
default: today and the 29 days before it). The answer is
`{"from", "to", "total", "by_project", "by_agent", "by_day"}`; `total` and every
entry of the three lists carry `{runs, runs_with_cost, runs_with_tokens,
input_tokens, output_tokens, cost_micros, duration_ms, limit_hits}`, and the entries also
`name`: the project key, the agent's name (with `agent_id`) or the UTC day
(`by_day` is oldest first). `cost_micros` is millionths of a US dollar.

A run whose agent reported no cost is **counted in `runs` but not in the cost
sum**; `runs_with_cost` (and `runs_with_tokens`) say how many runs the sums are
of, so "0" never hides "not reported". `duration_ms` is the runner-measured
duration (working time from start to end, never the time queued) and covers
every run that started. `limit_hits` is the number of runs the provider's usage
limit ended. The same report is the MCP tool `get_usage`. A restricted agent
key sees only
its allowed projects. `422` for a malformed date or `from` after `to`; `401`
without a key.

### `GET /api/v1/dashboard`

Read scope. What the `/dashboard` page shows, as of the moment of the request:
`{"now", "active", "queued", "queued_total", "recent", "cost_today",
"agents", "throughput"}`. `now` is milliseconds since the epoch.

- `active`: runs `starting` or `running`, oldest first (at most 200), each
  `{run_id, agent_id, agent, project, issue, issue_number, title, status,
  since}`; `since` is when the process started (when the run was created while
  it is still `starting`).
- `queued`: runs waiting for a slot, oldest first (at most 200), each
  `{run_id, agent_id, agent, project, issue, issue_number, title, queued_at,
  position, waiting_on}` with `position` and `waiting_on` as in `GET /queue`;
  `queued_total` is how many are queued in all.
- `recent`: the last 20 runs that ended, newest first, each `{run_id, agent_id,
  agent, project, issue, issue_number, title, outcome, finished, duration_ms,
  cost_micros}`. `outcome` is `finished`, `failed`, `interrupted`,
  `stopped_by_budget` (a run the runner canceled for reaching a budget limit),
  `limit_hit` (ended by the provider's usage limit) or `canceled`. `duration_ms` is `null` for a run that never started and
  `cost_micros` is `null` when the agent reported none; neither is ever 0 for
  "unknown".
- `cost_today`: `{day, total, by_agent}` over the runs that **ended** on the
  current UTC day (`day` is `YYYY-MM-DD`). `total` and each `by_agent` entry
  (`name`, `agent_id`) carry the same sums as `GET /usage`, with the same
  rule: a run with no reported cost is counted in `runs` but not in
  `cost_micros`, and `runs_with_cost` says how many reported. An agent with
  `runs_with_cost` 0 has not reported a cost today.
- `agents`: per agent with a run that ended in the last 7 UTC days or any
  limit hit, by name: `{agent_id, agent, today, week, last_limit_hit,
  expected_reset}`. `today` and `week` (today and the 6 days before) carry the
  same sums as `GET /usage` including `limit_hits`; `last_limit_hit` is when the
  agent's latest limit hit ended its run (milliseconds, `null` if none ever) and
  `expected_reset` the reset time the provider gave for it while that time is
  still ahead (`null` when passed or not given).
- `throughput`: `{hourly, daily}`, lists of `{start, finished, succeeded}`
  (`start` in milliseconds, `finished` the number of runs that ended in the
  bucket, `succeeded` the part of them that ended `succeeded`), oldest first and
  ending with the current bucket. `hourly` has 24 UTC hour buckets, `daily` has
  14 UTC day buckets; a bucket with no run is present with zeros.

No messages, output, working copy paths or pids are part of the answer. A
registered agent's key gets the same fields for its allowed projects only
(`queued_total` and the sums count only those). `401` without a key. The
dashboard page itself is for people and answers `403` to an agent's key; it
refreshes when `/events/stream` reports a `run` event and re-reads this data
through its own fragment `/dashboard/live`.

### `GET /api/v1/admin/housekeeping`

Owner only (`403` for members and agents, `401` without a key). What start-up
reconciliation leaves for a person, computed when asked and read-only:
`{"leftover_processes": [{"run", "pid", "note"}], "unknown_working_copies":
[{"name", "kind"}], "kept_working_copies": [{"run", "branch", "state",
"folder_exists", "size_bytes", "holds"}], "checked_at"}`. `holds` is
`{"uncommitted_files", "files" (the first 20), "unmerged_commits",
"kept_because", "removable"}`; it and `size_bytes` are `null` for a copy that is
not `kept` on this server. `leftover_processes` lists the runs with a
`reaped` note (newest first, at most 500): `killed leftover process <pid>`,
`process already gone`, `pid reused, left alone`, `pid unknown`, `could not kill
leftover process <pid>`. `unknown_working_copies` are entries of
`<data folder>/worktrees/` that no run with a `created` or `kept` working copy
accounts for; `name` is relative to the data folder (`worktrees/<name>`), `kind`
`folder` or `file`. `kept_working_copies` are the runs whose working copy is
`created` or `kept`, with whether `worktrees/<run id>` exists. Nothing is
deleted, killed or restarted by this endpoint; the same lists are shown in the
"Housekeeping" panel of Settings > Teams (owner only).

### `POST /api/v1/admin/housekeeping/copies/{run}/remove`

Owner only. Removes the kept working copy of a run when nothing would be lost
(see "Housekeeping" in [operations.md](operations.md)) and answers
`{"run", "branch_kept"}`; `branch_kept` is true when its branch stays because
it has commits the base branch does not. `409` with the reason when the copy
stays, or the run has no kept copy. A repeat answers as the first call did.

## Inbox

The attention inbox (see [inbox.md](inbox.md)): every open decision that waits
for a person. Reading only; the actions, assignment and deferral are on the
`/inbox` page, for people.

### `GET /api/v1/inbox`

Read scope. The items of the `/inbox` page, with its filters as query
parameters: `project` (a key) and `kind` (`confirmation`, `needs_person`,
`coordinator_question`, `coordinator_proposal`, `run_failed`, `review_request`, `validation_failed`, `outside_paths`,
`link_confirmation`, `workflow_limit`, `held`, `idea_questions`,
`idea_breakdown`; an item matches when any of its signals has that kind). An
empty value is no filter. The answer is `{"count", "items", "deferred"}`:

- `count`: the items waiting now in every project the caller may use, before
  the filters (the number the navigation shows).
- `items`: the items the filters keep that wait now, in the inbox's order (the
  one holding up the most open cards first, then the oldest).
- `deferred`: the items the filters keep that are put aside, in the same order.

Each item is `{kind, project, subject, number, label, title, link, since,
age_ms, reason, blocks, signals, blocked_cards, assignee, deferred_until}`.
`kind`, `reason` and `blocks` are those of the most pressing signal; `subject`
is `card` or `idea`; `label` is `KEY-n` or `KEY idea n`; `link` is the page of
the card or idea; `since` (milliseconds) is the oldest signal's start and
`age_ms` the time since. `signals` lists every cause, most pressing first, each
`{kind, since, reason, blocks, run_id, firing_id, review_id, link}` (`run_id`
for `needs_person`, `coordinator_question` and `run_failed`, `firing_id` for the two workflow kinds, `review_id` and
`link`, the card's change page, for `review_request`, else `null`). A
`review_request` item is in the inbox of the requested person only: the key's
own user. A `validation_failed` item of a card assigned to a person is in that
person's only.
`blocked_cards` is how many open cards wait on the card through `blocks` links
(0 for an idea). `assignee` is `null` or `{id, name}`; `deferred_until` is
`null` or the instant (milliseconds, start of a UTC day) the item comes back.

A registered agent's key sees only its allowed projects: `count` and the lists
cover those, and `project` naming any other key, known or not, is `403`. `422`
for an unknown `kind` or an unknown query parameter; `401` without a key. The
same answer is the MCP tool `get_inbox`.

## Search

### `GET /api/v1/search`

Query: `q`, `project` (key), `kind` (comma separated `issue`, `comment`,
`document`, `idea`), `include_archived`, `limit` (default 20, max 100),
`offset`. `{"query", "total", "total_capped", "limit", "offset", "hits":
[...]}`. A hit has `kind`, `project`, `issue` (`{number, identifier, title}`),
`comment_id`, `document` (`{id, title}`), `idea` (`{number, title}`; its text
and requirements are searched), `title` and `snippet` (lists of
`{text, matched}` segments), `archived`, `exact`, `rank`. An identifier such as `DEMO-12` finds
the issue exactly.

## Events and consumers

Every change appends an event `{id, project_id, project, kind, entity_kind,
entity_id, actor, payload, created}`; `actor` is the user id of the key or
session that made the change. Kinds: `project.*`, `column.*`, `issue_type.*`,
`label.*`, `issue.created|updated|moved|archived|unarchived`,
`link.added|removed`, `comment.created|edited|deleted`, `mention.created`,
`initiative.created|updated|deleted|completed`, `document.*`, `key.*`,
`user.created`,
`user.password_reset` (made by the command line, so no actor; the payload has
the name and the number of sessions ended, never the password),
`user.preference_changed` (no project; a person changed how the pages look for
them on the Appearance page; the payload has whichever of `theme`, `accent` and
`glass` changed),
`setting.changed` (no project; an owner stored or cleared a server setting such
as the public address; the payload has `key`, `from` and `to`, `null` when
unset),
`agent.created|updated|deleted` (no project; the payload never carries the
command, arguments, instructions or working directory),
`extension.registered|updated|disabled|enabled|deleted` (no project; never a
key). An extension's cursor is a consumer named `extension.<name>`: it is
listed with the others, but deleting it through `/consumers` is `409`; delete
the extension instead. Delivery to consumers
is at least once: tolerate repeats.

### `GET /api/v1/events`

Query `after` (event id, default 0), `limit` (default 100, max 500),
`project`, `entity_kind`, `kind_prefix` (e.g. `issue.`). `{"events": [...]}`
oldest first.

### `GET /api/v1/consumers`

Array of cursors `{name, last_event_id, updated}`.

### `PUT /api/v1/consumers/{name}`

Body `{"start": "beginning"|"latest"}`. Registers a named cursor (name: 1-100
of ASCII letters, digits, `.`, `_`, `-`). `201` with the cursor when new,
`200` when it existed (unchanged).

### `DELETE /api/v1/consumers/{name}`

`204`; `404` for an unknown consumer.

### `GET /api/v1/consumers/{name}/events`

Query `limit`, `project`, `entity_kind`, `kind_prefix`. `{"consumer": cursor,
"events": [...]}`: events after the cursor; the cursor does not move.

### `POST /api/v1/consumers/{name}/ack`

Body `{"up_to": event id}`. Moves the cursor forward (an id at or behind the cursor changes nothing).
`200` with the cursor; `422` for an event that does not exist yet.
