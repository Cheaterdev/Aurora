# Aurora MCP endpoint

`POST /mcp` speaks the [Model Context Protocol](https://modelcontextprotocol.io)
(Streamable HTTP transport, JSON-RPC 2.0). It uses the same API keys as the
REST API ([api.md](api.md)) and calls the same store functions, so a tool does
what the matching REST call does, with the key's user as the actor of every
event.

## Connecting

**Settings › MCP** (`/settings/mcp`, for the owner and members; `/mcp-setup`
redirects there) connects an assistant without a key to copy.

* **On the computer that runs Aurora**, the owner presses **Connect**. Aurora
  runs the `claude` program of the account it runs under: it removes an
  earlier user entry `aurora`, adds the new one with a new key
  (`claude mcp add --scope user`), and removes entries of single folders that
  lead to this same server, because Claude Code would use those first. The key
  of the connection before is revoked. **Codex** has the same button; there
  Aurora writes the entry into its `config.toml`. The menu connects again,
  makes the connection read-only and disconnects.
* **On any other computer**, **Copy one line** gives a line for PowerShell, bash
  and zsh, and on Windows **Download script** gives `connect-aurora.cmd`, which
  does the same by a double-click and deletes itself when it has worked. Claude
  Code then opens the browser, where the person signs in to Aurora and presses
  **Allow** (see "Browser sign-in").
* **Visual Studio Code** opens with its own installation question, and
  **Gemini CLI** has one line. **Something else** shows the address, makes a key
  to paste (shown once) and, for the owner, checks the connection.

Clients sign in only over https or at `localhost`. When Aurora is opened over
plain http from another computer, the line, the script and the editor link
carry a new key instead, so treat them as a password.

Without the page, a client needs two things: the URL
(`http://127.0.0.1:8787/mcp`, or the public address plus `/mcp`) and either
the browser sign-in or the header `Authorization: Bearer <key>`. Create a key
for the user the client should act as in **Settings › API keys**
(`/settings/keys`) or with `POST /api/v1/keys`: an agent user for an agent,
`read` scope for a client that only looks. Agents that Aurora starts itself need
none of this.

```bash
claude mcp add --scope user --transport http aurora http://127.0.0.1:8787/mcp
claude mcp login aurora
```

## Browser sign-in

OAuth 2.1 with PKCE (`S256`), as the MCP authorization specification describes
it. A client finds everything by itself from the `401`:

| Address | What it does |
|---|---|
| `/.well-known/oauth-protected-resource` (also with `/mcp`) | names this server as the place to sign in |
| `/.well-known/oauth-authorization-server` | lists the addresses below |
| `POST /oauth/register` | gives a client an id; nothing is stored |
| `/oauth/authorize` | asks the signed-in person, with a **Read only** switch |
| `POST /oauth/token` | exchanges the code for the access token |
| `POST /oauth/revoke` | ends a token that a sign-in made |

* The access token is an ordinary API key of the person who pressed **Allow**,
  named after the client ("Claude Code, signed in"). It does not expire; revoke
  it in **Settings › API keys**.
* The answer goes only to an `http` address on the person's own machine
  (`localhost`, `127.0.0.1`, `[::1]`). Any other is refused.
* A code works once, for a minute, and only with the verifier of the client that
  asked. A restart of the server in that minute means signing in again.
* Agent users cannot allow a client.

## Protocol notes

* **Stateless.** No session: the server issues no `Mcp-Session-Id`, and every
  request is judged by its own key. `initialize` can be repeated; skipping it
  works too.
* **No SSE.** A request is answered with one `application/json` response. The
  server never starts a message, so `GET /mcp` and `DELETE /mcp` are `405`.
* **Messages.** A JSON-RPC request gets `200` and its response. A notification
  (`notifications/initialized`, `notifications/cancelled`, ...) or a response
  from the client gets `202` with no body. A batch (array, 1 to 50 messages) is
  answered with an array of the responses, or `202` if it held only
  notifications.
* **Methods.** `initialize`, `notifications/initialized`, `ping`, `tools/list`,
  `tools/call`. Anything else is `-32601`. The server offers tools only
  (`capabilities.tools.listChanged` is false).
* **Revisions.** Supported: `2024-11-05`, `2025-03-26`, `2025-06-18`. The
  server answers `initialize` with the newest supported revision that is not
  newer than the client's, or its latest (`2025-06-18`) when the client's is
  older than all of them. An `MCP-Protocol-Version` header, if sent, must be a
  supported revision (`400` otherwise).
* **Limits.** The body is at most 1 MiB (`413`).
* **Origin.** A request with an `Origin` header whose host is neither the
  request's `Host` nor `localhost`, `127.0.0.1` or `[::1]` is refused with
  `403` (DNS rebinding protection). Clients that are not browsers send none.

## Authentication and permissions

* `Authorization: Bearer <key>` only. Session cookies are not accepted. No,
  unknown, malformed, revoked or expired key: `401` with
  `WWW-Authenticate: Bearer resource_metadata="..."`, which leads a client to
  the browser sign-in, and `{"error": ...}`.
* The key's user is the actor, and the user's rights are the key's rights
  (comments may only be edited or deleted by their author or the owner).
* A `read` key may use the tools annotated `readOnlyHint: true`. Calling any
  other tool returns an error result saying "this key is read-only".
* Owner-only operations (creating users, managing other users' keys, creating
  projects) are not exposed over MCP; use the REST API.
* A key of a registered agent (see `list_agents`) is limited to the agent's
  allowed projects, an empty list meaning none. A tool call that names another
  project returns an error result `this agent may not access project KEY`;
  `list_projects` and `search` show only allowed projects. If the agent is
  disabled every request is `403` "agent is disabled". Humans and agent users
  without a registry entry are not restricted.
* The key of a run that a workflow node started, or that such a run set off by a
  mention or an assignment, or that an automation started in answer to it, is
  limited further by the node's rights and scope. A
  refused tool call returns an error result starting
  `403:` that names the node and what is missing. Tools that change anything no
  node right covers (links, archiving, documents, areas, notes, webhooks) are
  refused. See "Rights and scope" in `docs/workflows.md`.
* A key of an extension (see `docs/extensions.md`) sees only the tools its
  permissions cover (`tools/list`), and calling another returns an error result
  naming the missing permission. `get_current_user` is always allowed. Search,
  agents, contexts, initiatives and the automation tools are not available to
  extensions (they use the automation endpoints with `automations.manage`).
  The webhook tools need `webhooks.manage`.
* Prompt templates (the first message of a run) and the preview are REST only;
  no MCP tool reads or changes them, so an agent cannot rewrite its own
  instructions. See "Prompt templates" in `docs/api.md`.

## Errors

* **Protocol errors** are JSON-RPC errors: `-32700` parse error (HTTP `400`),
  `-32600` invalid request (`400`, or `413` for an oversized body), `-32601`
  unknown method, `-32602` invalid params (no tool name, unknown tool name,
  `arguments` not an object, `initialize` without `protocolVersion`).
* **Tool errors** are normal results with `isError: true` and one text block
  that says what to fix, e.g. `invalid: ...`, `conflict: ...`, `not allowed: ...`,
  `... not found; check the project key, number or id`. A column that cannot be
  found lists the project's columns. Unknown arguments are errors too, so a
  misspelled field is never ignored silently.

## Results

A successful tool returns `content` with two text blocks (a short sentence, then
the JSON, for clients that ignore `structuredContent`), `structuredContent`
with the JSON, and `isError: false`. Times are Unix milliseconds. Lists are
bounded: descriptions are cut to 300 characters and comments to 2000
(`description_truncated` / `body_truncated` is then true; `get_issue` and
`get_document` return full text), and every list has a default page size and a
`next_offset` while more remain.

## Request ids (safe retries)

Every tool that changes data (the ones that are not `readOnlyHint`) accepts an
optional string argument `request_id`: 8 to 128 characters of `A-Z a-z 0-9 . _ : -`.
Call it again with the same `request_id` and the same arguments, for example
after a timeout, and the first result comes back instead of the change being
made twice. The repeated result has `_meta.idempotent_replay: true`; nothing is
changed and no event is written.

* The same `request_id` with other arguments (or for another tool) is an error
  result `invalid: request id was already used for a different request`. A
  malformed id is an error result too, and a read tool does not accept one.
* Only successful calls are remembered. A call that returned an error result
  changed nothing and can be repeated after the cause is fixed.
* An id belongs to the key's user and is shared with the REST API's
  `Idempotency-Key`; it is remembered for 7 days, and the id and the result are
  stored in the same transaction as the change, so a crash cannot apply a
  call twice. See "Idempotency" in [api.md](api.md) for the rules, the
  retention and the size limit (a result over 256 KiB is replayed as a note).

## Addressing

An issue is named by `issue: "DEMO-12"` or by `project: "DEMO"` plus `number: 12`.
In arguments that point at another issue (`parent`, `to`, `before`, `after`) a
bare number means an issue of the same project and `"DEMO-12"` must name the same
project. A column is named by `column_id`, `column` (name, case-insensitive) or
`state_type` (the first column of that type in board order): give one. Labels,
issue types and assignees may be given by name where the schema says so.

## Tools

There are 90 tools. The table lists every one with all its arguments; required
arguments are in **bold**. `ISSUE` stands for `issue` (`"DEMO-12"`) or `project`
plus `number`, one of the two forms. Every tool that changes data also takes
`request_id` (see Request ids). **RO** is `readOnlyHint`: a key with `read` scope
may call only these. **Extension** is the permission an extension needs;
`-` means the tool is not available to extensions. The table was made from a
live `tools/list`, and a test checks that every tool has a section below.

| Tool | Arguments | RO | Extension |
|---|---|---|---|
| `list_projects` | none | yes | issues.read |
| `get_project` | **project** | yes | issues.read |
| `list_issues` | **project**, column_id, column, state_type, label_id, label, assignee_id, parent, include_archived, archived_only, limit, offset | yes | issues.read |
| `get_issue` | ISSUE | yes | issues.read |
| `create_issue` | **project**, **title**, description, type_id, type, column_id, column, state_type, assignee_id, assignee, parent, initiative, priority, labels, request_id | no | issues.write |
| `update_issue` | ISSUE, title, description, type_id, type, assignee_id, assignee, parent, initiative, priority, labels, request_id | no | issues.write |
| `move_issue` | ISSUE, one of column_id / column / state_type, before, after, note, request_id | no | issues.write |
| `triage_issue` | ISSUE, **outcome**, **reason**, title, description, type_id, labels, areas, blocked_by, related, standalone_reason, questions, duplicate_of, cards, request_id | no | not for extensions |
| `archive_issue` | ISSUE, request_id | no | issues.write |
| `unarchive_issue` | ISSUE, request_id | no | issues.write |
| `add_comment` | ISSUE, **body**, parent, request_id | no | comments.write |
| `list_comments` | ISSUE, limit, offset | yes | comments.read |
| `list_artifacts` | ISSUE | yes | not for extensions |
| `get_artifact` | **artifact_id**, issue or project | yes | not for extensions |
| `get_artifact_review` | **artifact_id**, **revision**, issue or project | yes | not for extensions |
| `list_test_definitions` | **project** | yes | not for extensions |
| `get_test_definition` | **project**, **name** | yes | not for extensions |
| `get_validation_policy` | ISSUE | yes | not for extensions |
| `attach_artifact` | **name**, **media_type**, path or content_base64, kind, note, request_id | no | not for extensions; a run only |
| `edit_comment` | **comment_id**, **body**, issue or project, request_id | no | comments.write |
| `delete_comment` | **comment_id**, issue or project, request_id | no | comments.write |
| `link_issues` | ISSUE, **to**, **kind**, request_id | no | links.write |
| `unlink_issues` | **link_id**, issue or project, request_id | no | links.write |
| `create_follow_up` | ISSUE, team, context_id, **title**, description, type_id, priority, request_id | no | - |
| `get_issue_areas` | ISSUE | yes | - |
| `get_change` | ISSUE | yes | issues.read |
| `get_change_files` | ISSUE, revision | yes | issues.read |
| `get_change_diff` | ISSUE, from, to | yes | issues.read |
| `integrate_change` | ISSUE, **request_id** | no | - |
| `list_reviews` | ISSUE | yes | issues.read |
| `get_review` | ISSUE, **review** | yes | issues.read |
| `open_review` | ISSUE, revision, request_id | no | - |
| `request_reviewer` | ISSUE, **review**, **user_id**, request_id | no | - |
| `decide_review` | ISSUE, **review**, **decision**, note, request_id | no | - |
| `list_review_comments` | ISSUE, **review** | yes | issues.read |
| `add_review_comment` | ISSUE, **review**, **body**, parent, path, side, line, request_id | no | - |
| `edit_review_comment` | ISSUE, **review**, **comment**, **body**, request_id | no | - |
| `resolve_review_thread` | ISSUE, **review**, **comment**, **resolved**, request_id | no | - |
| `get_blocks` | ISSUE, or **run** | yes | - |
| `get_inbox` | project, kind | yes | - |
| `set_issue_areas` | ISSUE, **areas**, request_id | no | - |
| `set_card_cycle` | ISSUE, **cycle**, request_id | no | - |
| `get_area_map` | **project** | yes | - |
| `get_coordinator_notes` | **project** | yes | - |
| `pin_coordinator_notes` | **project**, **document**, request_id | no | - |
| `unpin_coordinator_notes` | **project**, request_id | no | - |
| `search` | **q**, project, kinds, include_archived, limit, offset | yes | - |
| `list_documents` | **project**, include_archived, limit, offset | yes | documents.read |
| `get_document` | **project**, **id**, max_body_chars | yes | documents.read |
| `create_document` | **project**, **title**, body, parent, request_id | no | documents.write |
| `update_document` | **project**, **id**, title, body, parent, base_revision, request_id | no | documents.write |
| `list_cycles` | **project**, state | yes | - |
| `get_cycle` | **project**, **id** | yes | - |
| `check_cycle` | **project**, **id** | yes | - |
| `list_initiatives` | **project**, status | yes | - |
| `get_initiative` | **project**, **id** | yes | - |
| `create_initiative` | **project**, **name**, description, status, target_date, request_id | no | - |
| `update_initiative` | **project**, **id**, name, description, status, target_date, request_id | no | - |
| `add_initiative_requirement` | **project**, **id**, **text**, **kind**, status, request_id | no | - |
| `update_initiative_requirement` | **project**, **id**, **requirement_id**, text, kind, status, request_id | no | - |
| `move_initiative_requirement` | **project**, **id**, **requirement_id**, **direction**, request_id | no | - |
| `remove_initiative_requirement` | **project**, **id**, **requirement_id**, request_id | no | - |
| `link_initiatives` | **project**, **id**, **kind**, **to**, request_id | no | - |
| `unlink_initiatives` | **project**, **id**, **link_id**, request_id | no | - |
| `list_ideas` | **project** | yes | - |
| `get_idea` | **project**, **number** | yes | - |
| `get_idea_proposal` | **project**, initiative or number | yes | - |
| `get_idea_discovery` | **project**, initiative or number | yes | - |
| `record_idea_discovery` | **project**, initiative or number, **version**, **existing**, **feasibility**, **size**, dependencies, alternatives, risks, open_questions, request_id | no | - |
| `get_idea_evaluation` | **project**, **number** | yes | - |
| `evaluate_idea` | **project**, **number**, **note**, outcomes, request_id | no | - |
| `confirm_idea_evaluation` | **project**, **number**, **evaluation_id**, request_id | no | - |
| `ask_idea_questions` | **project**, initiative or number, **version**, **questions**, request_id | no | - |
| `propose_idea_breakdown` | **project**, initiative or number, **version**, tasks, coverage, changes, removals, request_id | no | - |
| `accept_idea_proposal` | **project**, initiative or number, **proposal_id**, request_id | no | - |
| `refuse_idea_proposal` | **project**, initiative or number, **proposal_id**, **reason**, request_id | no | - |
| `decide_idea_open_tasks` | **project**, **number**, **choice**, tasks, request_id | no | - |
| `create_idea` | **project**, **title**, body, request_id | no | - |
| `update_idea` | **project**, **number**, title, body, request_id | no | - |
| `move_idea` | **project**, **number**, **stage**, version, request_id | no | - |
| `add_idea_requirement` | **project**, **number**, **text**, **kind**, status, request_id | no | - |
| `update_idea_requirement` | **project**, **number**, **requirement_id**, text, kind, status, request_id | no | - |
| `remove_idea_requirement` | **project**, **number**, **requirement_id**, request_id | no | - |
| `link_ideas` | **project**, **number**, **kind**, **to**, request_id | no | - |
| `unlink_ideas` | **project**, **number**, **link_id**, request_id | no | - |
| `attach_idea_document` | **project**, **number**, **document_id**, request_id | no | - |
| `detach_idea_document` | **project**, **number**, **link_id**, request_id | no | - |
| `list_idea_approvers` | **project** | yes | - |
| `set_idea_approver` | **project**, **user_id**, **approver**, request_id | no | - |
| `list_agents` | none | yes | - |
| `list_teams` | none | yes | - |
| `get_team` | **team** | yes | - |
| `get_brief` | ISSUE | yes | - |
| `save_team` | team, sort, name, description, duty, members, areas, command, args, projects, model, instructions, work_dir, role, on_assign, on_mention, enabled, max_concurrent, timeout_seconds, request_id | no | - |
| `get_usage` | from, to | yes | - |
| `list_runs` | issue, project, outcome, limit, offset | yes | - |
| `get_run` | **id** | yes | - |
| `get_current_user` | none | yes | always allowed |
| `list_contexts` | agent, archived | yes | - |
| `create_context` | **name**, instructions, agent, request_id | no | - |
| `update_context` | **id**, name, instructions, request_id | no | - |
| `reset_context` | **id**, request_id | no | - |
| `approve_context_instructions` | **id**, **version**, request_id | no | - |
| `archive_context` | **id**, request_id | no | - |
| `get_context_rules` | agent | yes | - |
| `set_context_rules` | **rules**, default_context, agent, request_id | no | - |
| `list_automations` | **project** | yes | - |
| `get_automation` | **project**, **id** | yes | - |
| `create_automation` | **project**, **name**, **trigger**, **actions**, condition, enabled, request_id | no | - |
| `update_automation` | **project**, **id**, name, trigger, condition, actions, request_id | no | - |
| `enable_automation` | **project**, **id**, request_id | no | - |
| `disable_automation` | **project**, **id**, request_id | no | - |
| `delete_automation` | **project**, **id**, request_id | no | - |
| `list_automation_firings` | **project**, rule, before, limit | yes | - |
| `list_workflows` | **project** | yes | - |
| `get_workflow` | **project**, **name** | yes | - |
| `list_workflow_activity` | **project**, **name**, before, limit | yes | - |
| `validate_workflow` | **project**, **definition** | yes | - |
| `create_workflow` | **project**, **definition**, request_id | no | - |
| `export_workflow_template` | **project**, **name**, template_name, version, description | yes | - |
| `import_workflow_template` | **project**, **template**, roles, name, plan_document, update, request_id | no | - |
| `update_workflow` | **project**, **name**, **version**, **definition**, request_id | no | - |
| `enable_workflow` | **project**, **name**, request_id | no | - |
| `disable_workflow` | **project**, **name**, request_id | no | - |
| `pause_workflow` | **project**, **name**, **reason**, request_id | no | - |
| `resume_workflow` | **project**, **name**, request_id | no | - |
| `delete_workflow` | **project**, **name**, request_id | no | - |
| `list_webhooks` | **project** | yes | webhooks.manage |
| `get_webhook` | **project**, **id** | yes | webhooks.manage |
| `create_webhook` | **project**, **name**, **url**, **kinds**, enabled, request_id | no | webhooks.manage |
| `update_webhook` | **project**, **id**, name, url, kinds, request_id | no | webhooks.manage |
| `enable_webhook` | **project**, **id**, request_id | no | webhooks.manage |
| `disable_webhook` | **project**, **id**, request_id | no | webhooks.manage |
| `delete_webhook` | **project**, **id**, force, request_id | no | webhooks.manage |
| `list_webhook_deliveries` | **project**, **id**, state, before, delivery, limit | yes | webhooks.manage |

Who may call a tool is the same as for the matching REST route (see the route
index in [api.md](api.md#route-index)): the tools that change contexts need a
person, or an agent with `manage_contexts` for itself (approving instructions is
for a person only); the tools that change automation rules need a person, or an
agent with `manage_automations`; the webhook tools are for the owner, and members
may read. Unknown arguments are errors.

### `list_projects`

No arguments. `{"projects": [{id, key, name, created}]}`.

### `get_project`

`project` (key). The project, `columns` (with `state_type`), `issue_types`,
`labels` and `initiatives` (with progress). Call it first to learn the ids.

```json
{"name": "get_project", "arguments": {"project": "DEMO"}}
```

### `list_issues`

`project`; optional `column_id` or `column`, `state_type`, `label_id` or `label`,
`assignee_id`, `context_id`, `parent` (issue number or `"none"`), `include_archived`,
`archived_only`, `limit` (25, max 100), `offset`. `{"issues", "total", "limit",
"offset", "next_offset"?}`.

```json
{"name": "list_issues", "arguments": {"project": "DEMO", "state_type": "started"}}
```

### `get_issue`

`issue` or `project` + `number`. The issue with `children`, `links`
(`blocks`, `blocked_by`, `related`, each with `link_id`), `documents`,
`comments_count`, `label_names`, `column` and `validation` (see "Validation on
a task" in `api.md`). A card that covers requirements of an idea also has
`serves`, as in `api.md`.

### `create_issue`

`project`, `title`; optional `description`, `type_id` or `type` (needed unless
the project has one type), `column_id` / `column` / `state_type` (default first
backlog column), `assignee_id` or `assignee` (team or user name; a person means their own team), `context_id`, `parent`, `initiative`
(id), `priority` (`urgent`, `high`, `medium`, `low`), `labels` (ids or names),
`request_id`. Returns the issue detail.

```json
{"name": "create_issue", "arguments": {"project": "DEMO", "title": "Fix login", "priority": "high", "labels": ["bug"]}}
```

### `update_issue`

`issue` or `project` + `number`, and at least one of `title`, `description`,
`type_id` / `type`, `assignee_id` / `assignee`, `context_id` (null clears it), `parent`, `initiative`,
`priority`, `labels` (replaces the set). Only what is passed changes; `null`
clears `description`, `assignee_id`, `assignee`, `parent`, `initiative` and
`priority`. The column is changed with `move_issue`. Optional `request_id`.

```json
{"name": "update_issue", "arguments": {"issue": "DEMO-12", "priority": null, "assignee": "alice"}}
```

### `move_issue`

`issue` or `project` + `number`; one of `column_id`, `column`, `state_type`;
optionally one of `before` / `after` (issue numbers in the target column).
Without them the issue goes to the end of the column. Optional `request_id`.

A project can require a passing check and done blockers before an agent moves a
card to a completed column (`docs/api.md`, "Completion policy"). When the rule
is not met the call fails (`isError`) and the card stays: the text says which
rule and gives the details as JSON (the open blockers, or the exit code and the
end of the check's output). The check can take minutes; the call waits for it.
Fix what it names, then call again.

If the card is marked as needing a person's confirmation ("Human confirmation"
in `docs/api.md`), pass `note` (what exactly the person should look at, at most
4000 characters). The call then fails with "ready for confirmation": the card
stays, one comment records the note, and only a person can confirm it or send
it back. Do not repeat the move; wait for the person. Without `note` the call
fails and nothing changes.

```json
{"name": "move_issue", "arguments": {"issue": "DEMO-12", "state_type": "completed"}}
```

### `triage_issue`

`issue` or `project` + `number`, `outcome` and `reason`, with the fields of that
outcome; optional `request_id`. Decides about a card in the wanted column of the
[intake gate](api.md#intake-gate), for people and the project's triage agent. The
outcomes and fields are those of
`POST /api/v1/projects/{key}/issues/{number}/triage` in `docs/api.md`. A refused
call changes nothing.

### `review_removal`

`issue` or `project` + `number`, then either `options`, `recommended` and `why`,
or `cannot_assess` (a reason) alone; optional `request_id`. Attaches the options
of the card's open removal request and recommends one, or gives the request back
to people, as the `review` and `cannot_assess` steps of
`POST /api/v1/projects/{key}/issues/{number}/removal` in `docs/api.md`. Nothing
is carried out.

In a project with the [removal gate](api.md#removal-gate), `archive_issue` and a
`move_issue` into a canceled column leave the card where it is and record a
removal request; the summary says so and the card in the answer carries
`removal`.

```json
{"name": "triage_issue", "arguments": {"issue": "DEMO-14", "outcome": "needs_info",
  "reason": "It does not say when it is done", "questions": ["Which pages?"]}}
```

### `archive_issue`

`issue` or `project` + `number`; optional `request_id`. Soft delete; the issue
keeps its number.

### `unarchive_issue`

`issue` or `project` + `number`; optional `request_id`. Restores an archived
issue.

### `add_comment`

`issue` or `project` + `number`, `body` (plain text, 1 to 20000 characters),
optional `parent` (id of a top-level comment, to reply) and `request_id`.
`@name` mentions a user
and emits `mention.created`, which an agent user's runner is woken by.

```json
{"name": "add_comment", "arguments": {"issue": "DEMO-12", "body": "Done, @alice please review"}}
```

### `list_comments`

`issue` or `project` + `number`; `limit` (30, max 100) and `offset` count
top-level comments; replies come with their comment. Oldest first.

### `list_artifacts`

`issue` or `project` + `number`. The card's artifacts (screenshots, icons,
reports, builds) in creation order, each with its newest revision as `latest`
and its `revision_count`. Reading only: an agent attaches a file with
`attach_artifact`, a person or script over REST (`docs/api.md`, "Artifacts").

### `get_artifact`

`artifact_id` and `project` or `issue`. The artifact with every revision's
metadata, oldest first: number, `storage` (`file` or `external`), `sha256`,
`size`, `media_type`, `run_id`, `source_revision`, who added it and when. The
result's `download` is the path of the file (replace `{number}`), served by
the REST API with the headers described there.

### `get_artifact_review`

`artifact_id`, `revision` and `project` or `issue`. The revision's approval
`state` (`pending`, `approved` or `rejected`) and every decision on it, oldest
first: who, `actor_kind` (`person` or `agent`), `approve` or `reject`, the
reason, and whether it `counted`. Reading only: deciding is a person's action
(`docs/api.md`, "Artifacts").

### `list_test_definitions`

`project`. The project's test definitions by name, as `test_definitions`, in
the shape `docs/api.md` ("Test definitions") describes. Reading only: the owner
creates and changes them over REST.

### `get_test_definition`

`project` and `name`. One definition as `test_definition`.

### `get_validation_policy`

The issue. What is required of it alone and the effective policy as
`validation_policy`, in the shape `docs/api.md` ("Validation policy") describes.
Reading only: the policy comes from the workflows that require tests.

### `attach_artifact`

For an agent's run only: the call must use the key the run was started with.
`name`, `media_type` (one of the allowed types in api.md; `application/octet-stream`
for anything else) and exactly one of `path` and `content_base64`; optional
`kind` and `note` (up to 1000 characters). The file goes to the card the run
works on, as a new artifact, or as the next revision when the card has one
of that name. `path` is read by the server from inside the run's working
copy (relative to it, or absolute); a path that leaves it, also through a
link, is refused, and a run on a remote worker has no such folder and sends
`content_base64`. The file is refused when it is over the size limit
(`too large`, nothing is stored) or empty. With a `request_id` a retry
attaches once.

The run, the agent and the commit the working copy is at (`source_revision`,
when it is a git working copy) are filled in by the server. There is no
argument for them: an unknown argument is an error. The run's record
(`GET /runs/{id}`, field `artifacts`) lists what it attached, with links,
and a `run.artifact_attached` event is written on the run. The first message
tells the agent about the tool while artifacts are on (the default;
`PUT /settings/artifacts` with `enabled: false` turns it off, and the tool
is then refused).

### `edit_comment`

`comment_id`, `body`, and `project` or `issue` to name the project; optional
`request_id`. Author or owner only.

### `delete_comment`

`comment_id` and `project` or `issue`; optional `request_id`. Author or owner
only; replies stay.

### `link_issues`

`issue` or `project` + `number`, `to` (number or `"KEY-n"`), `kind`:
`blocks` (this blocks `to`), `blocked_by` (`to` blocks this), `relates` or
`duplicates` (this is a duplicate of `to`).
Optional `request_id`. A duplicate link or a blocking cycle is an error result.

```json
{"name": "link_issues", "arguments": {"issue": "DEMO-12", "to": "DEMO-13", "kind": "blocks"}}
```

### `unlink_issues`

`link_id` (from `get_issue`) and `project` or `issue`; optional `request_id`.

### `create_follow_up`

`issue` or `project` + `number` of the task that needs the work, `team` (user id
or name) or `context_id` of who is to do it, `title`, and optionally
`description`, `done_when`, `type_id`, `priority` and `request_id`. An agent
has to give `description` and `done_when`; its task waits for a person and
starts no run. Makes a task for them
which blocks this one; with `team` it is assigned to that team, and `context_id`
picks among the areas it owns. Asking again the same with the same title returns
the open one (`created: false`). See `POST .../follow-ups` in [api.md](api.md).
An agent team needs the right to create cards, as for `create_issue`: see
[planning in a chat](api.md#planning-in-a-chat).

```json
{"name": "create_follow_up", "arguments": {"issue": "DEMO-12", "context_id": 3, "title": "Add the due date column", "description": "The export needs it.", "done_when": "The date is stored and listed."}}
```

### `get_issue_areas`

`issue` or `project` and `number`. The areas the issue declares and what its
latest run that kept changes did against them (`state` `match`, `mismatch` or
`unchecked`, `outside`, `changed_files`), as `GET
/projects/{key}/issues/{number}/areas`.

### `get_change`

`issue` or `project` and `number`. The task's change with its revisions, as
`GET /projects/{key}/issues/{number}/change` answers (`{"change",
"integration", "integration_allowed"}`; `change` is `null` when the task has
none, `integration` the newest attempt to integrate it). The summary names
the state, the identifier and the number of revisions.

### `integrate_change`

`issue` or `project` and `number`; `request_id` is **required**. Integrates
the task's change into the project's base branch on the server, as `POST
/projects/{key}/issues/{number}/change/integrate` does: for a person or a
coordinator agent of the project only, never for another agent or an
extension. The answer is `{"integration": ...}`; the summary says
"Integrated into <branch> at <revision>", or "Not integrated: n file(s)
conflict ..." with the files (nothing changed). A gate that blocks it (the
project's "allow integration" setting is off) is an error result with the
reason, and so is a provider failure; the same `request_id` answers a
blocked call the same again, and tries a failed one again. The same call
repeated never integrates twice.

### `list_reviews`

`issue` or `project` and `number`. The reviews of the task's change, oldest
first, as `GET /projects/{key}/issues/{number}/change/reviews` answers
(`{"reviews": [...]}`): state, whether the review is `current`, reviewers,
decisions with each actor's kind (`person` or `agent`), and
`person_approvals` and `agent_approvals` counted apart. Only a person's
approval makes a review `approved`.

### `get_review`

`issue` or `project` and `number`, and `review` (an id). One review, as
`GET .../change/reviews/{review}` answers (`{"review": ...}`).

### `open_review`

`issue` or `project` and `number`; optional `revision` (must be the newest).
Opens the review of the newest revision, as `POST .../change/reviews` does;
a revision with a review already answers it. The previous review's
reviewers are asked again.

### `request_reviewer`

`issue` or `project` and `number`, `review` and `user_id` (a person or an
agent). As `POST .../change/reviews/{review}/reviewers`; asking the same
one again changes nothing.

### `decide_review`

`issue` or `project` and `number`, `review`, `decision` (`approve`,
`request_changes` or `reject`) and optional `note`. As
`POST .../change/reviews/{review}/decisions`, with the same rules: approve
or request changes as a requested reviewer or the owner; reject as the
owner or a person member; never approve a revision whose run you made, and
only the owner approves one from a run they started. The decision is stored with your own kind, so an agent's approval
is recorded as an agent's and does not make the review approved. Pass
`request_id` so that a retry records one decision.

### `list_review_comments`

`issue` or `project` and `number`, and `review`. The review's comment
threads, as `GET .../change/reviews/{review}/comments` answers
(`{"threads": [...], "open": n}`).

### `add_review_comment`

`issue` or `project` and `number`, `review` and `body`; for a line comment
also `path`, `side` (`old` or `new`) and `line`; for a reply `parent` (the
thread's first comment) and no line. As
`POST .../change/reviews/{review}/comments`. Pass `request_id` so that a
retry adds one comment.

### `edit_review_comment`

`issue` or `project` and `number`, `review`, `comment` and `body`. Replaces
the text of your own comment (the owner may edit any), as
`PATCH .../comments/{comment}`.

### `resolve_review_thread`

`issue` or `project` and `number`, `review`, `comment` (any comment of the
thread) and `resolved` (true to resolve, false to reopen). For a requested
reviewer, the revision's author, the thread's author or the owner; setting
the state the thread has changes nothing.

### `get_change_files`

`issue` or `project` and `number`; optional `revision` (the newest when left
out). The files the revision changed against its run's base, as
`GET /projects/{key}/issues/{number}/change/files` answers (`{"files": ...}`).

### `get_change_diff`

`issue` or `project` and `number`; optional `from` (a revision id or `base`,
the default) and `to` (a revision id, the newest by default). The diff per
file, as `GET /projects/{key}/issues/{number}/change/diff` answers
(`{"diff": ...}`). The summary gives the number of files and lines.

### `set_issue_areas`

`areas` (an array of folders, files or named areas such as `@store`; an empty
array clears them), `issue` or `project` and `number`; optional `request_id`.
Replaces the list and answers like `get_issue_areas`. Runs of issues in the
same repository whose areas overlap do not start together.

### `get_blocks`

`issue` (or `project` and `number`), or `run` (a run id). Why the work is
blocked: every block an execution gate holds now, as `GET
/projects/{key}/issues/{number}/blocks` and `GET /runs/{id}/blocks` answer
(`project`, `issue`, `run_id`, `blocks`). For an issue it asks about its
queued runs, its pending workflow links and its assigned agent moving it into
each other column; for a run, about starting it while it is queued. Each block
has `operation`, `about`, `gate`, `reason`, `owner`, `lasting` and `lift`. The
summary lists the reasons, or says nothing blocks it.

```json
{"name": "get_blocks", "arguments": {"issue": "DEMO-12"}}
```

### `get_inbox`

Optional `project` (a key) and `kind` (one of the inbox kinds), the filters of
the `/inbox` page. Read only. The attention inbox as `GET /api/v1/inbox`
answers it: `count` (items waiting now in every project the caller may use,
before the filters), `items` (waiting now, in the inbox's order) and
`deferred` (put aside), each item with its kind, label, link, reason, signals,
`blocked_cards`, `assignee` and `deferred_until`. The summary lists each
waiting item's label and reason. A restricted key sees only its allowed
projects, and another `project` is refused. There is no tool to act on an
item: confirming, answering, assigning and putting aside are for people, on
the page.

```json
{"name": "get_inbox", "arguments": {"project": "DEMO", "kind": "confirmation"}}
```

### `get_area_map`

`project`. The project's named areas, each `{name, prefixes}`, as `GET
/projects/{key}/areas`. Each name is a project context with paths; change them
with `save_project_context`.

### `get_coordinator_notes`

`project`. Which document the project pinned as its coordinator notes, as `GET
/projects/{key}/notes`: `notes.pinned` is `null` or `{document_id, title, chars,
revision, updated}`. Read the text with `get_document`.

### `pin_coordinator_notes`

`project` and `document` (the document id); optional `request_id`. Owner-level
callers only: an agent's key is refused. Replaces a pinned document; a document
of another project is not found and an archived one is refused.

### `unpin_coordinator_notes`

`project`; optional `request_id`. Owner-level callers only. Removes the pin and
keeps the document.

### `search`

`q`; optional `project`, `kinds` (any of `issue`, `comment`, `document`),
`include_archived`, `limit` (10, max 50), `offset`. Hits carry the kind,
project, issue or document, a plain-text `title` and `snippet`. An identifier
like `DEMO-12` is found directly (`exact: true`).

### `list_documents`

`project`; optional `include_archived`, `limit` (100, max 500), `offset`. Tree
order, each with `depth`, no bodies.

### `get_document`

`project`, `id`; optional `max_body_chars` (50000). The document with
`revision`, `ancestors`, `children`, `links`, and `body_chars`.

### `create_document`

`project`, `title`; optional `body` (Markdown), `parent` (document id),
`request_id`.

### `update_document`

`project`, `id`, at least one of `title`, `body`, `parent` (`null`: top level);
pass `base_revision` (from `get_document`) to get a `conflict` error instead of
overwriting a newer edit. Optional `request_id`.

```json
{"name": "update_document", "arguments": {"project": "DEMO", "id": 3, "body": "# New", "base_revision": 2}}
```

### `list_cycles`

`project`; optional `state` (`planned`, `open`, `paused`, `closed`). The cycles
in their order, as in "Cycles" of `api.md`. There is no tool that creates a
cycle or changes its state.

### `get_cycle`

`project`, `id`. One cycle.

### `check_cycle`

`project`, `id`. What keeps the cycle from opening: `{ready, problems,
proposals}`, the same as `GET .../cycles/{id}/check` in `api.md`. It changes
nothing.

### `set_card_cycle`

`cycle` (the id of a cycle that is not closed, or `null` to take the card out),
`issue` or `project` and `number`; optional `request_id`. Owner keys only. The
card leaves the cycle it was in. Answers `{issue, cycle_id}`; `get_issue` and
`list_issues` show `cycle_id` too.

### `list_initiatives`

`project`; optional `status`. Initiatives with progress and health.

### `get_initiative`

`project`, `id`. The initiative with its requirements, links, documents and
issues. Who may change and approve what is the same as in "Initiatives" of
`api.md`; no tool approves a sketch.

### `create_initiative`

`project`, `name`; optional `description`, `status` (`proposed`: a sketch),
`target_date`, `request_id`.

### `update_initiative`

`project`, `id` and what to change; `null` clears `description` and
`target_date`. Optional `request_id`.

### `add_initiative_requirement`

`project`, `id`, `text`, `kind`; optional `status`, `request_id`.

### `update_initiative_requirement`

`project`, `id`, `requirement_id` and any of `text`, `kind`, `status`.

### `move_initiative_requirement`

`project`, `id`, `requirement_id`, `direction` (`up` or `down`). Returns the
requirements in their order.

### `remove_initiative_requirement`

`project`, `id`, `requirement_id`.

### `link_initiatives`

`project`, `id`, `kind`, `to`: "`id` depends on `to`".

### `unlink_initiatives`

`project`, `id`, `link_id` (from `get_initiative`).

### `list_ideas`

`project`. Read only. The ideas with stage and version, and every link between
them. Who may change what is the same as in "Ideas" of `api.md`.

The idea tools work on initiatives, since every idea is one. They take idea
numbers, not initiative ids, and what they change shows in `get_initiative`.

### `get_idea`

`project`, `number`. Read only. One idea with requirements, links and
documents, plus `coverage` (the cards of each requirement and their state),
`progress`, `offered_done`, `delivered`, `after_delivery` and the current
`evaluation` once it is delivered, `difference` after an edit of a planned idea and
`open_tasks` of a dropped one, as in `api.md`.

### `get_idea_proposal`

`project`, and `initiative` or `number`. Read only.
`{proposal, auto_accept, cards}`, as the `GET` of an idea's proposal in
`api.md`; `proposal.duplicates` lists the existing cards and initiatives it
looks like repeating.

The planning tools (this one, the discovery tools, `ask_idea_questions`,
`propose_idea_breakdown`, `accept_idea_proposal` and `refuse_idea_proposal`)
take the initiative's id as `initiative`, or the idea's number as `number`, but
not both. An initiative that is not planned is a conflict.

### `get_idea_discovery`

`project`, and `initiative` or `number`. Read only. `{reports}`, the idea's
discovery reports, the newest version first, as the `GET` of an idea's discovery
in `api.md`.

### `record_idea_discovery`

`project`, `initiative` or `number`, `version`, `existing`, `feasibility`,
`size`, and the lists `dependencies`, `alternatives`, `risks` and `open_questions`. What the
planner found out before it proposes, once per version of the idea. The same
callers as `ask_idea_questions`.

### `get_idea_evaluation`

`project`, `number`. Read only. `{evaluations}`, the idea's evaluation notes,
the newest (current) first, as the `GET` of an idea's evaluation in `api.md`.

### `evaluate_idea`

`project`, `number`, `note`, and optionally `outcomes`
(`[{requirement_id, verdict, remark?}]`, `verdict` being `met`, `partly_met` or
`not_met`). How the outcome of a delivered or done idea compares with its
requirements. The owner's or an approver's note is confirmed at once; an agent
may only propose one from a workflow run whose node has the right `plan_ideas`,
and not once the idea has a confirmed note.

### `confirm_idea_evaluation`

`project`, `number`, `evaluation_id`. Confirms the agent's note, which must be
the idea's current one. For the owner or an approver, never an agent.

### `ask_idea_questions`

`project`, `initiative` or `number`, `version`, `questions` (1-20 texts). Moves
the idea to `needs_answers`. For the owner, an approver or the idea's planner run (see
"Planning ideas" in `workflows.md`).

### `propose_idea_breakdown`

`project`, `initiative` or `number`, `version`; `tasks` and `coverage`, and for
an idea that has cards also `changes` and `removals`, shaped as in `api.md`:

- `tasks`: `[{key, title, goal, done_when, size, team, depends_on?}]`, `size`
  being `small`, `medium` or `large`. `team` names the team that does the task,
  or a person for their own team. `depends_on` names tasks of the breakdown by
  key, or cards of the same project as `KEY-n`. A key must not look like
  `KEY-n`.
- `coverage`: `[{requirement_id, tasks}]`, tasks by key (or the idea's cards as
  `KEY-n`).
- `changes`: `[{card, title?, goal, done_when, depends_on?}]` for unfinished
  cards of the idea; `depends_on` adds blockers as for a task.
- `removals`: `[{card, reason}]`.

A dependency on a card of another project, on a missing or archived card, on
itself or on a card being removed is refused as invalid. A task without a team
that can take it, a dependency cycle,
also through the `blocks` links between the cards named, and a new or changed
card failing the readiness checks are problems of the proposal. Checked at
once. The same callers as `ask_idea_questions`.

### `accept_idea_proposal`

`project`, `initiative` or `number`, `proposal_id`. Owner or approver, never an
agent.

### `refuse_idea_proposal`

`project`, `initiative` or `number`, `proposal_id`, `reason`. Owner or approver, never an agent.

### `decide_idea_open_tasks`

`project`, `number`, `choice` (`keep`, `park` or `remove`); optional `tasks`
(card numbers). For a dropped idea. Owner or approver, never an agent.

### `create_idea`

`project`, `title`; optional `body`.

### `update_idea`

`project`, `number`; any of `title`, `body`.

### `move_idea`

`project`, `number`, `stage`; optional `version`. Moves between `draft` and
`proposed`; people with the permission also approve, drop and confirm done.
Done is refused unless the idea is offered as done (`offered_done`).

### `add_idea_requirement`

`project`, `number`, `text`, `kind`; optional `status`.

### `update_idea_requirement`

`project`, `number`, `requirement_id`; any of `text`, `kind`, `status`.

### `remove_idea_requirement`

`project`, `number`, `requirement_id`.

### `link_ideas`

`project`, `number`, `kind`, `to`. A cycle of `depends_on` or `part_of` links
is refused.

### `unlink_ideas`

`project`, `number`, `link_id`.

### `attach_idea_document`

`project`, `number`, `document_id`.

### `detach_idea_document`

`project`, `number`, `link_id`.

### `list_idea_approvers`

`project`. Read only.

### `set_idea_approver`

`project`, `user_id`, `approver` (true or false). Owner only.

### `list_teams`

No arguments. Read only. Every agent team and human team, as `GET
/api/v1/teams` in [api.md](api.md).

### `get_team`

`team` (user id or name). Read only.

### `get_brief`

`issue` or `project` + `number`. Read only. Returns `brief`: what an agent team
would be told at the start of a run of this card. It has the team that holds it,
the rules, folders and instructions of its area (the card's context, else the
team's only one in the project), the project rules, the card with its comments,
links and documents, the checks the validation policy asks for, and how to
report.

A member of a human team does the team's cards with their own agent: read the
brief, move the card to `started`, work, leave one handoff comment with
`add_comment` and move it to `completed`. The agent acts as that person and can
do nothing they cannot. See [agents.md](agents.md#cards-of-a-human-team).

### `save_team`

Without `team` it makes one and needs `sort` (`agent` or `human`); with `team`
it changes that one. Owner only. The fields are those of `POST` and `PATCH
/api/v1/teams` in [api.md](api.md).

```json
{"name": "save_team", "arguments": {"sort": "human", "name": "designers", "members": ["alice"]}}
```

### `list_agents`

No arguments. Read only. The registered agents with their trigger switches,
limits and allowed projects (a registered agent sees only the allowed ones
among them); the command, arguments and instructions are never included.

### `get_usage`

Optional `from` and `to` (UTC days, `YYYY-MM-DD`; default the last 30 days).
Read only. The same report as `GET /api/v1/usage`: totals and a breakdown per
project, per agent and per day, each with `runs`, tokens, `duration_ms`
(working time from start to end, queued time excluded), the reported cost and
`limit_hits`, the runs the model provider's usage limit ended. A restricted key
sees only its allowed projects.

### `list_runs`

Optional `issue` (`KEY-n`), `project`, `outcome`, `limit` and `offset`. Read
only. Runs newest first with the same fields as `GET /api/v1/runs`, among them
`outcome`, `outcome_reason` and `outcome_detail` (see "How a run ends" in
[agents.md](agents.md)). Never the first message or the output. An agent's key
sees no working copy folder, note or process information.

### `get_run`

`id`. Read only. One run, as in `list_runs`.

### `update_plan`

`plan`: a list of at most 50 steps, each `{"step": "...", "status": "pending" | "in_progress" | "completed"}`.
The agent's short plan for the run it is in, sent again whole as steps start
and end. The tool stores nothing itself: the runner reads the call from the
agent's output and shows the plan on the run's page and in the runs list
("Step 2 of 4").

```json
{"name": "update_plan", "arguments": {"plan": [{"step": "Read the handler", "status": "completed"}, {"step": "Fix the redirect", "status": "in_progress"}]}}
```

### `list_contexts`

Optional `agent` (registry id; default: your own entry when you are a
registered agent) and `archived`. Read only. The agent's contexts: name,
status, instructions with their version and author, when and by which run it
was last used, and whether a session is saved. The saved session itself is
never shown to an agent.

### `create_context`

`name`, optional `instructions` and `agent` (default: your own entry). Creates
a named context. An agent may only do this for itself and only when its
registry entry allows it (`manage_contexts`); you are recorded as its author.

### `update_context`

`id`, and `name` and/or `instructions`. Every change of the instructions text
raises their version. Same rights as `create_context`.

### `reset_context`

`id`. Drops the saved session so the next run in the context starts fresh.

### `approve_context_instructions`

`id` and `version`. A person approves the instructions an agent wrote for a
context, so runs may be told them (instructions a person wrote count as
approved). Agents are refused. Refused when the instructions are at another
version now.

### `archive_context`

`id`. Archives the context. Same rights as `create_context`.

### `get_context_rules`

Optional `agent` (default: your own entry). Read only. The agent's rules for
choosing a context, `{rules: [{kind, value, context}], default_context}`: the
first rule whose label (`kind` `label`) or issue type (`issue_type`) the issue
has selects the context named `context`; `default_context` is used when none
matches.

### `set_context_rules`

`rules` (the whole ordered list, at most 50), optional `default_context` and
`agent`. Replaces the agent's rules; a name that does not exist yet is created
empty the first time a run needs it. Same rights as `create_context`.

### `list_project_contexts`

`project`. Lists contexts and agent links. Use a context ID when creating,
updating, or filtering issues in that project.

### `save_project_context`

`project`, `name`, optional `instructions`, `archived`, `paths`,
`limit_paths`, `context_id`, and `request_id`. The owner can create a context or
replace the fields of an existing context by passing its ID; absent
`instructions` are kept. The agent team that owns an area and may manage its
contexts (`manage_contexts`) changes its `instructions` and `paths` only, and
its instructions wait for a person's approval
([api.md](api.md#put-apiv1projectskeycontextsid)). `limit_paths`
limits runs in the context to its paths ([agents.md](agents.md#limiting-changes-to-a-contexts-paths));
it is on for a new context and kept when absent. No tool allows a revision that
breaks the limit.

### `set_project_context_agent`

`project`, `context_id`, `agent_id`, optional `model`, `effort`, `unlink` and
`request_id`. Only the owner can change links. Omit model or effort to inherit
the agent's configuration. Pass `unlink: true` to remove the link.

The automation tools manage rules that react to events (see
`docs/automations.md` for the triggers, the condition grammar and the actions).
Reading needs only access to the project; changing needs the right to manage
rules: a person, or an agent whose registry entry has `manage_automations` and
which is registered for the project (others get "not allowed"). All of them take
`project`; the changing ones take a `request_id`.

### `list_automations`

`project`. The rules of the project, with trigger, condition, actions, on or off
and the last firing.

### `get_automation`

`project`, `id`. One rule.

### `create_automation`

`project`, `name`, `trigger` (an event kind), `actions` (1 to 5), optional
`condition` (an object) and `enabled` (default on). The rule is checked as a
whole and refused with the reason when it is not valid.

### `update_automation`

`project`, `id` and any of `name`, `trigger`, `condition` (`{}` clears it) and
`actions` (replaces the list).

### `enable_automation`

`project`, `id`. Turns a rule on. It reacts from then on, not to what happened
while it was off.

### `disable_automation`

`project`, `id`. Turns a rule off.

### `delete_automation`

`project`, `id`. Deletes the rule; its firing log stays.

### `list_automation_firings`

`project`, optional `rule`, `before` (a firing id, to page back with
`next_before`) and `limit`. The firing log, newest first.

The workflow tools manage agent workflows (see `docs/workflows.md`). People may
use them all; an agent needs `manage_workflows` and the project on its list, may
not turn a workflow on, or edit or delete one that is on, and may resume only a
pause an agent made. The links of nodes act only on a server started with
`AURORA_WORKFLOW_ENGINE=1`, action blocks either way (see
[Known gaps](workflows.md#known-gaps)). There are
no tools to confirm, reject or dismiss a firing or to accept a plan: those are
for people, over [REST](api.md#agent-workflows).

### `list_workflows`

`project`. `{"workflows": [...]}`, each with its whole definition.

### `get_workflow`

`project`, `name`. One workflow, with its [`plan`](workflows.md#the-plan) when
it names one.

### `list_workflow_activity`

`project`, `name`, optional `before` (a firing id, to page back with
`next_before`) and `limit`. `{"firings": [...], "next_before": ...}`: what the
workflow's links did or wait to do, newest first, as in the
[activity endpoint](api.md#get-apiv1projectskeyworkflowsnameactivity).

### `validate_workflow`

`project`, `definition`. `{valid, problems, definition}`; saves nothing.

### `create_workflow`

`project`, `definition`. Saves a new workflow, off, at version 1.

### `export_workflow_template`

`project`, `name`, optionally `template_name`, `version`, `description`. The
workflow as a [template](workflows.md#templates). Changes nothing.

### `import_workflow_template`

`project`, `template` (a file, `"starter"`, `"batch-check"` or `"card-webhook"`), `roles` (role to agent name or
`{"create": {...}}`), optionally `name`, `plan_document` and `update`. Saves the
[template](workflows.md#templates) as a new workflow, off; refused until every
role has an agent. A newer version of a workflow's template is only
[offered](workflows.md#updates), with the differences, until `update` is sent.
`{"workflow": ..., "template": "...", "template_version": 1,
"created_agents": [], "update": null}`.

### `update_workflow`

`project`, `name`, `version` (the one you read), `definition`. Replaces the
definition and raises the version.

### `enable_workflow`

`project`, `name`. A person only.

### `disable_workflow`

`project`, `name`.

### `pause_workflow`

`project`, `name`, `reason`. [Pauses](workflows.md#pausing) a workflow that is
on. `{"workflow": ..., "stopped_runs": []}`; to cancel its runs as well, use the
REST call.

### `resume_workflow`

`project`, `name`. `{"workflow": ..., "held": [...], "held_runs": [...],
"changes": [...], "omitted_changes": 0}`, as over [REST](api.md#agent-workflows).
For a person it also ends a pause the workflow [made
itself](workflows.md#automatic-pauses). An agent may end only a pause an agent
made; otherwise the tool error starts `403:`.

### `delete_workflow`

`project`, `name`.

The webhook tools manage the webhooks of a project (see `docs/webhooks.md`).
The owner manages them; members may read the webhooks and the delivery log;
agents cannot use them at all ("not allowed"); an extension needs
`webhooks.manage`. All of them take `project`; the changing ones take a
`request_id`. There is no tool to rotate a secret: use the REST API or ask the
owner.

### `list_webhooks`

`project`. The webhooks with URL, subscribed kinds, on or off, why the server
switched one off, and the number of deliveries waiting. Secrets are never listed.

### `get_webhook`

`project`, `id`. One webhook.

### `create_webhook`

`project`, `name`, `url`, `kinds` (event kinds or families such as `issue.*`;
there is no default) and optional `enabled` (default on). The answer carries the
signing `secret`, **shown once**: a repeat of the call with the same
`request_id` returns `secret: null` and `secret_replayed: true`, and the request
log never keeps the secret.

### `update_webhook`

`project`, `id` and any of `name`, `url` and `kinds` (replaces the list).

### `enable_webhook`

`project`, `id`. Turns a webhook on. It sends what happens from then on, not what
happened while it was off.

### `disable_webhook`

`project`, `id`. Turns a webhook off.

### `delete_webhook`

`project`, `id`. Deletes the webhook and its delivery log.

### `list_webhook_deliveries`

`project`, `id` and optional `state` (`pending`, `delivered` or `failed`),
`before` (a delivery id, to page back with `next_before`) and `limit`. The
delivery log, newest first. With `delivery` it returns that one delivery with
every try (time, outcome, HTTP status, duration, the start of the answer and the
error).

### `get_current_user`

No arguments. The key's user, its role and the key's scope.

## For agents

An agent connects with the key of its agent user and may do everything the
tools above allow with the user's rights: read projects, issues, documents and
search; create, change, move, archive and link issues; comment; write
documents. It cannot create users, keys or projects, nor administer anything
(use the REST API with the owner's key). The built-in first message tells an
agent to move its issue to a `started` column before working and to a
`completed` one when done, using `move_issue` with `state_type`.
