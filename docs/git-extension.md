# The Git extension (`aurora-git`)

`aurora-git` is an Aurora extension that links cards to GitHub commits and pull
requests. It is a separate program (`crates/aurora-git`) that talks to Aurora
only over HTTP with an extension key, exactly as any extension written by
someone else would (see [extensions.md](extensions.md)). It shares no code with
the server.

GitHub sends it webhooks; it answers by writing to the board:

* a commit or pull request that mentions a card key (`DEMO-25`) gets **one
  comment** on that card;
* the comment is **edited** when the pull request changes state, never
  repeated;
* a **merged** pull request can **move** the card, if you configure that.

GitHub is the only host supported. GitHub Apps and OAuth, GitLab, Bitbucket and
posting status back to GitHub are future work; only the webhook-driven
direction exists.

This extension is not the server's own version control. Run worktrees and
branches, a task's change and its revisions, the Changes tab and integrating a
change into the base branch are built into Aurora and described in
[version-control.md](version-control.md); `aurora-git` never runs git and does
not read or write changes.

## Set it up

### 1. Register the extension in Aurora (a person with the owner role)

```text
POST /api/v1/extensions
{
  "name": "git",
  "version": "1.0.0",
  "api_version": 1,
  "description": "Links cards to GitHub commits and pull requests.",
  "permissions": ["issues.read", "comments.read", "comments.write", "issues.write"]
}
```

The answer holds the key (`aur_...`) **once**; keep it in a secret store.

| permission | why |
|------------|-----|
| `issues.read` | check that a named card exists, read its column, list projects and columns |
| `comments.read` | find the comment it wrote earlier, so it can edit instead of adding another |
| `comments.write` | add and edit those comments |
| `issues.write` | only needed if you configure moves |

It needs no events, so it does not ask for `events.read`. When it starts it
checks its key against `GET /api/v1/extensions/self` and, if a permission is
missing, stops and names it. Give it the fewest permissions that work: leave out
`issues.write` if it should only comment.

### 2. Run it

```text
set AURORA_URL=http://127.0.0.1:8787
set AURORA_EXTENSION_KEY=aur_...
set AURORA_GIT_WEBHOOK_SECRET=a-long-random-string
cargo run --release -p aurora-git -- --config aurora-git.json
```

(On Linux and macOS use `export` instead of `set`.) The key and the secret are
read from the environment or the config file, never from the command line, and
are never logged.

`AURORA_URL` is Aurora's address as `http://host:port`. The extension speaks
plain HTTP to Aurora, so run it on the same machine as the server or on a
private network. If Aurora is only reachable over HTTPS, put the extension
beside it and use Aurora's local address; `https://` is refused with a message.

### 3. Add the webhook in GitHub

In the repository: **Settings, Webhooks, Add webhook**.

| field | value |
|-------|-------|
| Payload URL | where the extension listens, for example `https://hooks.example.com/github` |
| Content type | `application/json` |
| Secret | the same string as `AURORA_GIT_WEBHOOK_SECRET` |
| Events | **Let me select individual events**: *Pushes* and *Pull requests* |

GitHub's *Recent Deliveries* tab shows each delivery and its answer, and
**Redeliver** repeats one.

## Configuration

Settings come from a JSON file (`--config <file>` or `AURORA_GIT_CONFIG`); the
environment overrides the file. Unknown fields are an error.

| setting | environment | file | default |
|---------|-------------|------|---------|
| Aurora address | `AURORA_URL` | `aurora_url` | required |
| extension key | `AURORA_EXTENSION_KEY` | `aurora_key` | required |
| webhook secret | `AURORA_GIT_WEBHOOK_SECRET` | `webhook_secret` | required |
| listen address | `AURORA_GIT_LISTEN` | `listen` | `127.0.0.1:8788` |
| state file | `AURORA_GIT_STATE` | `state_file` | `aurora-git-state.json` in the current folder |
| projects | | `projects` | empty: every project the key can read |
| default branch | | `default_branch` | empty: the repository's own default branch |
| moves | | `moves` | none |

```json
{
  "projects": ["DEMO"],
  "default_branch": "main",
  "moves": {
    "DEMO": { "pr_opened": "started", "pr_merged": "completed" },
    "*":   { "pr_merged": "Done" }
  }
}
```

`moves` is per project key, with `*` for any other. A value is a **column
name** (case-insensitive) or a **state type** (`backlog`, `unstarted`,
`started`, `completed`, `canceled`; the first column of that type). With no
`moves` entry, nothing moves: opening or merging only comments.

The state file holds the ids of deliveries already handled (the latest 5000).
Keep it where the extension can write: it is replaced atomically.

## What it does

* **Which cards.** Keys of the form `KEY-123` in a commit message (up to 100
  commits per push), a pull request's title, body and branch name. The match is
  case-insensitive (`demo-25` is `DEMO-25`) and stands on word boundaries: `DEMO-25a`
  and `my_DEMO-25` are not keys. A key of a project that is not in `projects`, or
  of a card that does not exist, is ignored. At most 20 keys per event.
* **Branch names.** On a push the branch name speaks for the newest commit only,
  so a long branch does not bury a card in comments.
* **Comments.** Each comment starts with a hidden marker
  (`<!-- aurora-git:owner/repo@<commit> -->` or `...#<number> -->`), then the
  kind, repository, short id or number, title, author login, URL and, for pull
  requests, the state (`open`, `draft`, `merged`, `closed`). The extension finds
  its own comment by the marker and edits it; a commit already attached is never
  posted again. Text from GitHub is flattened to one line, cut to a sane length
  and made unable to mention people. Aurora's API has no writable development
  list on a card, so comments are where the link lives.
* **Moves.** A pull request that is **opened or reopened** moves the card to
  `pr_opened`, except that a card already in a completed or canceled column stays
  put. A pull request **merged into the default branch** moves the card to
  `pr_merged`. Closing without merging, and merging into another branch, never
  move a card.
* **Refused moves.** The move goes through the public API, so the project's
  completion policy and human confirmation apply to it as to any agent. When
  Aurora refuses (`409`), the extension does not retry; it adds a line to its
  pull request comment saying why (Aurora also writes its own refusal comment).
  Someone then completes the card by hand.
* **Not done.** Reviews (`pull_request_review`), `create`, `delete` and every
  other event are acknowledged and ignored. Nothing is written back to GitHub.

## Answers and retries

| status | meaning |
|--------|---------|
| `200` | handled, already handled (a repeated delivery id), a ping, or an event it does not use |
| `400` | the body is not JSON, or no `X-GitHub-Delivery` |
| `401` | the signature is missing or wrong (nothing is read from the body) |
| `413` | the body is over 5 MiB |
| `503` | Aurora could not be used right now (down, slow, or rate limiting beyond a few seconds, with `Retry-After`); the delivery is **not** marked handled, so redeliver it from GitHub |
| `500` | something repeating will not fix, such as a missing permission; the message says what |

Choice made: when Aurora is unavailable the extension answers `503` and keeps no
queue of its own. GitHub does not retry failed deliveries by itself; press
**Redeliver** in the webhook's *Recent Deliveries* once Aurora is back. A `429`
from Aurora with a short `Retry-After` is waited out (up to 5 seconds, three
tries); a longer one becomes a `503` carrying the same `Retry-After`.

Handling is safe to repeat. A delivery is recorded in the state file only after
everything it asks of Aurora succeeded, and every request to Aurora carries a
request id made from the delivery id, so a crash in between, or a redelivery,
applies the work once.

## Security notes

* **The webhook secret** is what proves a request came from GitHub: every
  delivery's `X-Hub-Signature-256` (HMAC-SHA256 of the raw body) is checked, in
  constant time, before anything else. Use a long random value.
* **The extension key** acts as the extension. Treat it like a password and give
  it the fewest permissions.
* **Exposure.** The listener binds to loopback by default. GitHub has to reach
  it, so put a reverse proxy in front that terminates TLS and forwards only the
  webhook path; the extension itself speaks plain HTTP.
* Text in commits and pull requests comes from other people: it is treated as
  data, shortened and stripped of mentions before it is written to a card.

## Trying it without GitHub

Start Aurora and the extension, then send a signed sample delivery. The
signature is `sha256=` and the hex HMAC-SHA256 of the exact body bytes under the
secret:

```text
BODY='{"ref":"refs/heads/main","after":"abc1234","repository":{"full_name":"acme/widgets"},
"commits":[{"id":"abc1234def","message":"Fix parser (DEMO-1)","url":"https://example.com/c/abc1234","author":{"username":"octocat"}}]}'
SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "$AURORA_GIT_WEBHOOK_SECRET" | sed 's/^.* //')
curl -i http://127.0.0.1:8788/ -H "X-GitHub-Event: push" -H "X-GitHub-Delivery: try-1" \
  -H "X-Hub-Signature-256: sha256=$SIG" -H "Content-Type: application/json" -d "$BODY"
```

Card `DEMO-1` then has a comment for commit `abc1234`. Sending the same delivery
id again answers `duplicate delivery ignored`; a wrong signature answers `401`.

## Troubleshooting

| symptom | check |
|---------|-------|
| the extension exits at start naming permissions | update its manifest (`PUT /api/v1/extensions/{id}`) to include them |
| the extension exits with "Aurora refused the extension key" | the key is wrong, rotated, or the extension is disabled |
| GitHub shows `401` | the secret in GitHub differs from `AURORA_GIT_WEBHOOK_SECRET` |
| GitHub shows `503` | Aurora is down or rate limiting; redeliver when it is back |
| GitHub shows `500` with a permission message | the key lacks the permission it names |
| a card gets no comment | the key is not in `projects`, the card does not exist, or the key is inside a longer word |
| the card is not moved | no `moves` entry for the project, the pull request was not merged into the default branch, or the completion policy refused (see the card's comments) |
| it starts but does nothing after a crash | the state file is damaged: the extension refuses to start rather than handle old deliveries again; fix or remove it |
