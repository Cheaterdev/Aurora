# Webhooks

A webhook sends the events of one project to a URL you run, so another system
can react: post to a chat, start a build, keep a copy. Every delivery is signed,
a failed one is tried again with growing waits, and the log shows every try.

This page is for the person who runs the receiver. The endpoints are in
`docs/api.md` (Webhooks); the server settings are in `docs/operations.md`.

## Making one

`POST /api/v1/projects/{key}/webhooks` (owner only, or an extension with
`webhooks.manage`):

```json
{
  "name": "deploys",
  "url": "https://hooks.example.com/aurora",
  "kinds": ["issue.moved", "comment.*"]
}
```

* `url` is `https`. Plain `http` is accepted only for hosts the owner allowed
  with `--webhook-allow-host`, or for any host when the owner starts the server
  with `--allow-insecure-webhooks`. `localhost` and literal addresses that are
  not public are refused unless allowed the same way (see
  [where webhooks may send](#where-webhooks-may-send)).
  Credentials in the URL are refused; put no secret in the URL (use the
  signature). Redirects are not followed.
* `kinds` is required, and may be empty for a webhook that only
  [workflows](#what-a-workflow-sends) send to: the event kinds to send,
  `issue.moved`, or a family,
  `issue.*`. They are the kinds extensions can read (`docs/extensions.md`):
  project, column, issue type, label, issue, link, comment, document and run
  events. Users, keys, agents, backups, automations and webhooks are not sent.
  Only events of the webhook's own project are sent.
* The answer carries `secret`, a random value starting `whsec_`. **It is shown
  once**, here and when you rotate it. Store it where the receiver can read it.
  A webhook starts from the end of the event log: it sends what happens after
  it was made.

Turn a webhook off with `.../disable` and on with `.../enable`; turned on again
it starts from the current end of the log and does not send what it missed.
`.../ping` sends a `webhook.ping` event to the URL, even while the webhook is
off, to check the URL and your verification.

## What arrives

A `POST` with `Content-Type: application/json`. The body is the event in the
same envelope extensions read, `api_version` 1; fields are only ever added
within a version:

```json
{
  "id": 412,
  "kind": "issue.moved",
  "time": 1764000000000,
  "actor": {"id": 1, "name": "cheater", "kind": "human"},
  "subject": {"kind": "issue", "id": 7},
  "project": "DEMO",
  "payload": {"from_column_id": 3, "to_column_id": 5},
  "api_version": 1
}
```

Headers:

| header | value |
|--------|-------|
| `X-Aurora-Event` | the event kind |
| `X-Aurora-Delivery` | the delivery id; the same on every try of one delivery |
| `X-Aurora-Timestamp` | unix seconds, set again on each try |
| `X-Aurora-Signature` | `sha256=` and the hex HMAC-SHA256 of `<timestamp>.<body>` with the secret |
| `User-Agent` | `Aurora-Webhooks/1` |

## What a workflow sends

A workflow's [send webhook](workflows.md#sending-a-webhook) block sends to the
webhook it names, whatever `kinds` that webhook has, and nothing reaches it by
subscription. It is the same request and envelope, with `kind` (and
`X-Aurora-Event`) `workflow.webhook_sent`, the `automation` user as `actor` and
the workflow as `subject`. The `payload`:

```json
{
  "workflow": "notify",
  "link": "tell",
  "webhook": "ci",
  "issue": {"id": 7, "key": "DEMO-4", "title": "Fix it", "state_type": "completed"},
  "trigger": {"id": 411, "kind": "run.finished", "payload": {}}
}
```

`issue` is the card as it was when the block acted. `trigger` is the event that
set the workflow off, with its own payload as in the event log; for a block
after another it is the one that set off the first.

## Check the signature

Compute the HMAC over the timestamp header, a dot, and the **raw body bytes**,
with the secret as the key, and compare with the header in constant time. Refuse
a timestamp more than five minutes from your clock, so a recorded request cannot
be replayed later. Sketch (Python):

```python
import hmac, hashlib, time

def verify(secret: str, timestamp: str, signature: str, body: bytes) -> bool:
    if abs(time.time() - int(timestamp)) > 300:
        return False                      # too old (or too new)
    signed = timestamp.encode() + b"." + body
    expected = "sha256=" + hmac.new(secret.encode(), signed, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, signature)
```

The server's own check, tested against RFC 4231 vectors, is
`aurora::webhooks::signing::verify` in `crates/aurora/src/webhooks/signing.rs`.

## Deliveries repeat: be idempotent

Delivery is **at least once**. The same delivery can arrive twice: when the
server stopped while a request was in flight, when your answer did not get
back, or when a person asked for a redelivery. Remember the `X-Aurora-Delivery`
ids you have handled (or make the work safe to repeat) and answer `2xx` for a
repeat. Deliveries of one webhook are sent oldest first when possible, but
**order is not guaranteed**: a retry of an older event can arrive after a newer
one. Use the event `id` and `time` if order matters.

## Success, failure and retries

A try succeeds on any `2xx` answer within the timeout (10 seconds by default).
A timeout, a refused connection, a TLS error or any other status is a failure.
A failed delivery is tried again after growing waits, each moved by up to 20%
at random: 10 s, 30 s, 2 min, 10 min, 1 h, 6 h. It is given up (`failed`) after
the 7th try, or when the next try would fall more than 24 hours after the
delivery began. `410 Gone` ends it at once, without further tries, and changes
nothing else. A person can send a failed delivery again
(`.../deliveries/{id}/redeliver`): it keeps its delivery id and gets a fresh
budget of tries.

A webhook whose tries fail 50 times in a row (any success resets the count) is
switched off by the server: `disabled_reason` says so and a
`webhook.auto_disabled` event is written. Turn it on when the receiver is
back.

At most four requests are in flight at once (`--webhook-max-in-flight`). The
answer's first 4 KiB is kept in the log.

## The log

`GET .../deliveries` lists deliveries (state `pending`, `delivered` or
`failed`); one delivery lists every try with its time, outcome (`ok`, `failed`
or `refused`), HTTP status, duration, the start of the answer and an error text.
The error text never contains the secret. Members can read the log. The owner can trim old entries with
`--retain-webhook-log-days` (off by default). The events that record webhook
changes (`webhook.created`, `.updated`, `.enabled`, `.disabled`, `.deleted`,
`.secret_rotated`, `.auto_disabled`, `.ping`) are part of the audit trail. They
never hold the secret, and only the host of the URL, never its query string.

## Where webhooks may send

Before connecting, the server resolves the host once and **refuses** any target
that is loopback, private, link-local (this includes `169.254.169.254`),
unique-local, shared (carrier-grade NAT), multicast or reserved. It connects to
the address it checked, so a name cannot answer differently the second time.
The try is logged as `refused` and nothing is sent. To reach a receiver on your
own network, the owner starts the server with `--webhook-allow-host <host>` for
that host, or `--allow-insecure-webhooks` for all of them.

What can be told from the URL alone (`localhost`, a literal address) is already
refused when the webhook is saved (`422`). Other names are only resolved when a
try is made.

## After a restart

The webhook's cursor and its waiting deliveries are kept in the database. After
a restart or a crash the sender carries on; a request that was in flight at the
time is made again (see above). `aurora check` and the backups include the
webhook tables; a backup holds the secrets, so protect it like the data file.

## The page

`/p/<key>/settings/webhooks` (**Project settings** in the project's menu, then
**Webhooks**; the older `/p/<key>/webhooks` leads there) is for people.
It lists the project's webhooks with an on/off switch and the subscribed kinds;
a webhook the server switched off says why. A webhook opened from the list says
which [workflows send to it](#what-a-workflow-sends) and holds:

* Its name, address and kinds, to change and save. Workflows find a webhook by
  name, so a rename [writes the new name into them](workflows.md#sending-a-webhook),
  also over the REST API and MCP.
* **Deliveries**, newest first, each with its state (`pending`, `delivered`,
  `failed`, or `refused` when the policy stopped the last try), why the last try
  failed and, under **Every try**, each try: time, outcome, HTTP status,
  duration, and the start of the answer or the error. While a delivery waits,
  the log updates by itself.
* **Redeliver** (on a delivery that is not waiting) sends it again with the same
  delivery id.
* **Send a test** sends a `webhook.ping` event, even while the webhook is off.
* **New secret** asks first, then shows the new signing secret once; the old
  one stops working at once.
* **Delete** removes it with its log. The question names the workflows that send
  to it. The API and MCP refuse such a deletion unless asked with `force`.

**New webhook** takes a name, the URL, the kinds (one per line) and whether to
start turned on. The answer to that form shows the signing secret **once**; it
is not on the list, in any later page, in the request log or in an event. The
owner uses the forms; members see the page and the log. Agents get `403`. The
forms are refused from another site, and every form carries a request id, so
sending one twice changes nothing.

The same things are available to people and extensions through the REST API
and to people, and extensions with `webhooks.manage`, through the MCP tools
(`docs/mcp.md`; there is no tool to rotate a secret).

## Trying it

`webhook_receiver` is a small receiver for this machine. It prints the headers
and body of each request, checks the signature and the timestamp, notes a
delivery id it saw before, and answers `200`:

1. Start the server with `--webhook-allow-host 127.0.0.1`, since a webhook may
   not send to this machine otherwise.
2. Under Webhooks in the project settings, make a webhook with the URL `http://127.0.0.1:9000/`
   and the kinds `issue.*`. Copy the secret it shows.
3. Run the receiver with that secret (it reads it from the environment and
   never prints it):

   ```text
   AURORA_WEBHOOK_SECRET=whsec_... cargo run --example webhook_receiver
   ```

   On Windows PowerShell: `$env:AURORA_WEBHOOK_SECRET = "whsec_..."` first, then
   `cargo run --example webhook_receiver`.
4. Press **Ping**, or move an issue. The receiver prints `signature: ok` and the
   page's log shows the delivery as `delivered`.

`--port <n>` changes the port. `--status 500` makes it answer `500`, so the log
shows failed tries, the waits between them and **Redeliver**. A wrong secret
prints `signature: REFUSED` and answers `401`. Leave `AURORA_WEBHOOK_SECRET` out
and nothing is verified.
