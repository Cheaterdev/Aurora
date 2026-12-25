# Security

This page is the threat model in one place: who can do what, which data is
secret, what the server protects you from and what it does not. Settings
named here are listed in [configuration.md](configuration.md).

**Read this first.** Aurora is built to run on one machine you control, for a
small group you trust. An agent is a program that runs with the same operating
system rights as the server. Aurora limits what an agent can do **through
Aurora**; it does not sandbox the program (see "What agents can and cannot do").

## Who can do what

| Who | How they sign in | What they can do |
|---|---|---|
| **Owner** | Password (web pages, `POST /auth/sign-in`) and keys | Everything: users, keys, agents, extensions, webhooks, project settings, templates, backups through the command line. There is one owner, made at `/setup`. |
| **Member** | Password and keys | A person who is not the owner: reads and changes projects, cards, comments, documents; starts and cancels runs; confirms cards; reads webhooks and transcripts. Cannot manage users, agents, extensions, webhooks or settings. The current release creates no members; a data file from an older one may hold them. |
| **Agent** | A key | A user of kind `agent`. Without a registry entry it has the rights of a member's key. A **registered** agent is limited to its allowed projects and loses the rights listed below. |
| **Extension** | A key | A user of kind `extension`. Only what its permissions grant, in every project. |
| **Worker** | A worker key, made by pairing | A remote machine running the `aurora-worker` program. Only the routes under `/api/v1/worker/`, for its own runs; `403` everywhere else (see "Remote workers" below). |
| **Anyone else** | Nothing | Only `GET /health`, `POST /setup` (until an owner exists) and `POST /auth/sign-in`. Every other route answers `401`. |

A key acts as its own user and cannot act as another. A key has a scope: `read`
may use only `GET` and `HEAD`; `write` (the default) may use everything its user
may. The route-by-route table is in [api.md](api.md#route-index).

Checked on a scratch server: a registered agent's key gets `403` for
`POST /projects` ("this agent may not create projects"), `POST /dashboards`,
`POST /agents/{id}/runs`, `GET /consumers`, `GET /projects/{key}/webhooks` and
`GET /runs/{id}/transcript`; a `read` key gets `403` for any change ("this key
has read scope and cannot change anything"); an extension without
`issues.write` gets `403 this extension lacks the permission issues.write`.

## Secrets and how they are kept

| Secret | How it is stored | Where it is shown |
|---|---|---|
| Password | Argon2id hash with its own salt. Minimum 10 characters. | Never. A sign-in for an unknown name does the same work, so timing does not tell whether a name exists. |
| API key (`aur_...`, 256 bits random) | SHA-256 hash and a short prefix for listing. | Once, in the response that creates or rotates it (`Cache-Control: no-store`). A repeat of that request returns `"key": null`. |
| Session | The cookie holds a random token; the database holds its SHA-256. A session ends 30 days after its last use, and on sign-out or `reset-password`. | The cookie only. |
| Webhook secret (`whsec_...`) | **Plain text**, in its own table: it signs every delivery, so it cannot be hashed. | Once, when created or rotated. |
| Context `session_ref` | Plain text. An agent program's session reference may contain secrets. | To the owner and members only; never to an agent's key, an event or a log. |
| Run key | A key like any other, made for one run and revoked in the transaction that ends it. It is also written, in plain text, to `runs/<id>/mcp.json` for a command named `claude` (or when `{mcp_config}` is used). The file stays after the run, with a dead key. On a remote worker the file is deleted when the run ends. | The agent process. |
| Worker key (`aur_...`) | On the server: SHA-256 hash and prefix, like any key. On the worker: plain text in `worker.toml`, readable only by the account that paired (see "Remote workers"). | Once, in the answer to `aurora-worker pair`. |
| Pairing code | SHA-256 hash; valid 10 minutes, one use. | Once, on the Workers page. |

Passwords, session tokens and keys are never written to the log, to an event or
to a stored response. A test (`crates/aurora/tests/secure_defaults.rs`) checks
the log and the event log after sign-ins, key creation and rotation, failed
sign-ins and a rate limit. Events about prompt templates, instructions and
repository paths carry lengths and flags, not the text.

**Sensitive data that is not a secret by name.**

* **Transcripts** (`transcripts/<run id>.log`) hold everything an agent printed:
  file contents, error messages, and anything it echoed. Aurora replaces the
  run's own key with `[key]` and the repository path with `the repository`
  (exact match, best effort); nothing else is scrubbed. Only the owner and
  members can read them through Aurora, and they are not available over MCP.
* **A run's first message and `output_tail`** are stored with the run and shown
  to the owner and members only, with anything shaped like a key stored as
  `aur_[redacted]`.
* **Session references** of contexts, see the table.
* **Card text** is data from people (and from agents). It is never executed.
  Templates insert it as plain text and never read it again as a template.

## The network: TLS, cookies, requests

* The server listens on `127.0.0.1` over plain HTTP by default. Anything that
  leaves the machine should use TLS: `--tls-cert` and `--tls-key`, or a reverse
  proxy that terminates TLS with an `https://` `--public-url`. Without TLS on a
  non-loopback address the server logs one warning at start. Passwords and keys
  cross the network in clear text over plain HTTP.
* With TLS the server sends `Strict-Transport-Security: max-age=31536000`.
  Plain HTTP sent to the TLS port is not answered. Checked with a self-signed
  certificate: `/health` over HTTPS answered with the header, and `curl` over
  plain HTTP to the same port got no answer.
* The session cookie is `HttpOnly; SameSite=Lax; Path=/`. With TLS (or an
  `https://` public URL) it is also `Secure` and named `__Host-aurora_session`:

  ```text
  set-cookie: __Host-aurora_session=10de15d0...; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000; Secure
  ```

  A header such as `X-Forwarded-Proto` is not believed.
* **CSRF.** A request that changes data and authenticates with the cookie must
  carry `X-Requested-With: aurora`; otherwise it is `403` ("requests that change
  data with a session cookie need the header X-Requested-With: aurora"). Requests
  with `Authorization: Bearer` do not need it, because a browser does not add
  that header on its own.
* **MCP** accepts keys only (no cookies), and refuses a request whose `Origin`
  host is neither the request's own host nor loopback (protection against DNS
  rebinding).
* **Browser sign-in** for MCP clients (see [mcp.md](mcp.md)): the person must
  press **Allow** on a page of this server, from this server; the answer goes
  only to their own machine; the code works once, for a minute, with PKCE.
* **One-click Connect** runs `claude` and changes the settings of the account
  Aurora runs under, so it is refused to anyone but the owner in a browser on
  that computer, not through a proxy.
* **Rate limits** (per process, in memory; `0` turns one off): 5 failed
  sign-ins per user name and 20 per address in 15 minutes, 600 calls a minute
  per key, 120 a minute per address without valid credentials. Over the limit
  the answer is `429` with `Retry-After`. A locked sign-in is refused before the
  password is checked, so the answer never says whether a name exists. Checked
  with `--api-rate-per-key 5`: the sixth call in a minute got `429` and
  `retry-after: 11`; the sixth wrong password for one name got `429` and
  `retry-after: 900`. Behind a reverse proxy you run, set `--trust-proxy` so the
  address is the proxy's `X-Forwarded-For` entry; set it only if every request
  really comes through the proxy.
* Bodies are limited (MCP: 1 MiB; requests with an `Idempotency-Key`: 2 MiB).
  Unknown JSON fields are refused.

## Webhooks and the address check (SSRF)

A webhook makes the server send an HTTP request to a URL a person typed. That
is a way to reach things only the server can reach, so every try is checked:

1. The host name is resolved once.
2. If **any** address it resolves to is loopback, private, link-local (this
   includes the cloud metadata address `169.254.169.254`), unique-local, shared
   (carrier-grade NAT), multicast or reserved, the try is refused: nothing is
   sent, and the delivery log says `refused`.
3. The connection goes to the address that was checked, so a name that answers
   differently a second time cannot redirect it.
4. The URL must be `https`. A plain `http` URL is refused when the webhook is
   saved (`422`), except for hosts the owner allowed, or for every host with
   `--allow-insecure-webhooks`. `localhost` and literal non-public addresses are
   refused at saving in the same way.

`--allow-insecure-webhooks` lifts the checks for every webhook;
`--webhook-allow-host <host>` lifts the address check for named hosts (a receiver
on your own network). Both are owner decisions made at start-up, not API
settings. A name is only resolved when sending, so a webhook can still be saved
with a URL whose every try is refused. Deliveries are signed with the
webhook's secret (see [webhooks.md](webhooks.md)); the receiver must check the
signature.

## What agents can and cannot do

**Through Aurora.** An agent's key, and the key of each of its runs, can read
and change the cards, comments, documents, links and (with the right registry
flags) contexts and automation rules of the projects on its allow-list. It
cannot:

* use another project, create projects, users or keys, or change project
  settings that name a folder on the machine (`repo_path`, `base_branch`);
* read or change prompt templates, instructions, webhooks, extensions, other
  agents' contexts, consumers or transcripts, or change the completion policy;
* start or cancel runs, or confirm a card a person marked for confirmation;
* move a card into a completed column when the project's completion policy or
  human confirmation says no (see [agents.md](agents.md));
* use an instruction it wrote for itself until a person approves that version.

Disabling the agent (or its user) turns all of this off at once, and ends queued
runs for it.

**On the machine.** The command is an ordinary program started as the same
operating system user as the server. Aurora starts it in its own working
folder and contains its process tree so it can be stopped, but it does **not**
restrict which files it reads or writes, which network it reaches or which
programs it starts. It inherits the server's environment variables except those
starting with `AURORA_`. It can therefore read the data file and the backups if
the server's user can. Treat registering an agent as giving that program the
server's account. Ways to reduce the risk: run the server as a dedicated
low-rights user; keep the data folder and backups readable only by that user
and keep secrets out of the server's environment; give an agent a `work_dir` or
use per-run working copies; set `max_run_seconds` and `max_cost_micros`; use
the completion policy and human confirmation for results that matter.

**Prompt injection.** Text on a card, in a comment or in a linked document may
tell an agent to do something, and Aurora cannot make a model ignore it. The
limits above (allowed
projects, no user or key management, policy and confirmation on completion, a
budget per run) are what keeps a misled agent small.

## Remote workers

A worker runs agents on another machine for this server; setup is in
[workers.md](workers.md).

* **The worker key** is a key of the kind `worker`, bound to one worker. It is
  accepted only on the routes under `/api/v1/worker/` (the poll and the
  reports on runs the worker holds under their lease); every other route, MCP
  and the pages get `403`. Every other key, the owner's included, gets `403` on
  those routes. A stolen worker key can claim the queued runs that worker may
  take, and so read their first messages and use their run keys until each run
  ends; it cannot read cards or transcripts, change settings, pair, create keys
  or report on another worker's runs. **Revoke** on the Workers page stops it
  at once and ends the worker's active runs `interrupted`.
* **The key file.** `aurora-worker pair` writes the address and key to
  `worker.toml` (on Windows in `%LOCALAPPDATA%\Aurora\worker`) under a
  temporary name whose access list allows only the current account and SYSTEM,
  then renames it into place; on Linux and macOS the file is readable only by
  its owner. It is not encrypted otherwise. If it may have been copied, revoke
  the worker and pair again.
* **Plain HTTP.** The worker refuses a plain `http://` server address that is
  not this machine unless `--allow-http` is given, and saves that permission
  for that one address. Use an `https://` address (a reverse proxy with a
  certificate from a public authority) on any network you do not fully trust.
* **Agents on the worker** run as the account the worker runs as, with the
  same limits as on the server ("What agents can and cannot do"). The worker
  key never reaches them: every `AURORA_*` variable of the worker is dropped
  from the agent's environment, and the run key is removed from the output the
  worker sends. Git credentials stay on the worker; a project's clone address
  that contains a password or token is refused.

## Extensions

An extension is a separate program with its own key and fixed permissions (see
[extensions.md](extensions.md)). Aurora never logs the key and never puts it in
events, and a leaked key is replaced with `rotate-key`. An extension is **not
sandboxed**: it runs wherever you run it. Give it the fewest permissions that
work, store its key like a password and treat event payloads as data from other
people.

## Backups and the data folder

A backup is a full copy of the database and the transcripts. It therefore holds
everything above: password and key hashes, webhook secrets in plain text,
session references, run messages and transcripts, and every card. Aurora does
not encrypt the data file or the backups. Keep the data folder, the
`<db>.backups` folder and any copy you take (a cloud drive, a USB disk, an
off-site share) at the same protection as the server: file permissions that only
the server's user can use, and disk encryption on laptops and removable media.
Do not put the data folder in a cloud-synced or network folder; the server
refuses that unless `--allow-unsafe-location` is given, because corruption and
lost writes are likely there.

Restoring an old backup brings back old keys and sessions that were valid at
that time. After restoring a copy that may have leaked, rotate keys and
webhook secrets and run `aurora reset-password` for the owner.

## When something is lost or leaked

| Event | What to do |
|---|---|
| A key leaked | `DELETE /api/v1/keys/{id}` or `POST /api/v1/keys/{id}/rotate`; for an extension `POST /extensions/{id}/rotate-key`. The old key stops at once. |
| A worker key or `worker.toml` leaked | Revoke the worker on the Workers page (or `POST /api/v1/workers/{id}/revoke`), then pair the machine again with a new code. |
| A webhook secret leaked | `POST /projects/{key}/webhooks/{id}/rotate-secret`, then update the receiver. |
| The owner password is lost | Stop the server, run `aurora reset-password <name> --db <file>`. Sessions end; API keys stay. |
| The data file or a backup was copied by someone else | Treat every secret in it as leaked: rotate all keys and webhook secrets, reset passwords. |
| An agent did something wrong | Disable it (`POST /agents/{id}/disable`), cancel its runs, read the transcript, and look at the card's history: everything it did is recorded under its name. |

## What Aurora does not protect against

* Someone with access to the server's machine or to its data folder.
* A malicious or compromised agent program or extension, beyond the limits on
  what it may do through Aurora.
* Traffic on a network without TLS.
* A weak owner password: the only protection is the minimum length of 10 and
  the sign-in limits.
* Denial of service by a person who holds a valid key beyond the per-key rate
  limit.
