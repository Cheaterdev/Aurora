# Settings

**Settings** in the sidebar (`/settings`) holds the server's settings, the
agents and workers, and each person's own keys and appearance. Every tab has
its own address, so links and the back button work without a script.

| Tab | Address | Who can open it |
|---|---|---|
| Network | `/settings/network` | Owner |
| Access | `/settings/access` | Owner |
| Users | `/settings/users` | Owner |
| API keys | `/settings/keys` | Owner and members |
| Agents | `/settings/agents` | Owner and members |
| Workers | `/settings/workers` | Owner |
| Artifacts | `/settings/artifacts` | Owner |
| MCP | `/settings/mcp` | Owner and members |
| Appearance | `/settings/appearance` | Owner and members |

`/settings` opens Network for the owner and API keys for a member. A member's
tab bar shows only API keys, Agents, MCP and Appearance; the other tabs answer
`403`. Agent users do not see the Settings entry and are refused.

## Network

**Public address**: the `http(s)://` address people and workers use to reach
the server. Links in agent runs, the worker pairing command and the MCP setup
use it. The owner can save or clear it here while the server runs; a saved
address is used at once, without a restart. When the server was started with
`--public-url` (or `AURORA_PUBLIC_URL`) the flag wins: the field is locked and
the tab says so, and a saved address is used again once the flag is gone.
Changing between `http` and `https` signs everyone out.

**Set at start-up** shows the listen address, the port, TLS and trust-proxy.
These change only with a restart, using the flags in
[configuration.md](configuration.md).

## Access

Read only. Shows how people sign in and the limits the server runs with, each
with the start flag that sets it:

* People sign in with a name and password (at least 10 characters); agents and
  scripts use API keys. A session ends after 30 days without use.
* Secure session cookie: on with `--tls-cert` or an `https` public address.
  Strict transport security: on with `--tls-cert` and `--tls-key`.
* Rate limits: failed sign-ins per user name (`--signin-failures-per-user`)
  and per address (`--signin-failures-per-address`) within 15 minutes; API
  calls a minute per key (`--api-rate-per-key`) and per address without a key
  (`--api-rate-per-address`); client address from `X-Forwarded-For`
  (`--trust-proxy`). 0 turns a limit off. The counts are kept in memory, so a
  restart resets them.

To change one, restart the server with the flag. A forgotten password is reset
with `aurora reset-password` while the server is stopped.

## Users

Every user, one row each: name, kind and role (Person with Owner or Member,
Agent user, Extension) and state (Active or Disabled).

**New agent user** creates a user with no password that acts only through
its keys; give it a key in API keys. A name that is blank or already taken is
refused with the reason under the field. People cannot be added here, roles
cannot be changed and users cannot be switched off: the server has no way to
do these yet. The same list and the same add are in the REST API
(`GET` and `POST /api/v1/users`).

## API keys

The keys, grouped under the user they act as. The owner creates keys for any
person or agent user, and rotates or revokes them; agent users themselves are
made in Users. A member sees and manages only their own keys. A secret is shown once, when a key is created or rotated. See
[install.md](install.md#api-keys).

## Agents

Every agent as a row, with a filter, and for the owner **New agent** and
**Housekeeping**. A member sees the agents but cannot
create or change them. An agent's own page (`/agents/{id}`) and its contexts
(`/agents/{id}/contexts`, `/agents/{id}/contexts/{context}`) keep their
addresses and open inside Settings with the Agents tab marked. See
[agents.md](agents.md).

## Workers

The workers page (owner only): each worker with its state, tools, runs,
settings form and history, why worker runs wait, **Add worker** for a pairing
code, and revoking a worker. When no public address is set it says so and
links to Network. See [workers.md](workers.md).

## Artifacts

The size limits (largest file, total per project, with the defaults 25 MiB and
1 GiB) and, for each project, its own total, the revisions kept per artifact,
the list of files retention would remove and **Free space now**. See
[artifacts.md](artifacts.md).

## MCP

* **Endpoint**: the full MCP address with a Copy button when a public address
  is set; otherwise `/mcp` and a link to Network.
* **Connect a client**: the server URL (the browser's own address when no
  public address is set), the client environment, a setup guide for Claude
  Code, Codex, VS Code (with **Open in VS Code**), Gemini CLI and other
  clients, and **New key**. The new key's secret is shown once, ready
  to paste into Codex or Claude Code. For the owner in a browser on the
  server's own machine, **Set up & open** writes the configuration for them.
  The guides carry `AURORA_API_KEY` or `YOUR_AURORA_API_KEY` in place of a
  key; no existing key is shown.
* **Tools**: what the endpoint offers, each marked "Read" or "Write".
* **Check connection** (owner only) sends one request from the server to its
  own MCP endpoint (the public address, or the listen address when none is
  set) and shows "Connected" or "Not connected" with the reason.

See [mcp.md](mcp.md).

## Appearance

Each person's theme (Automatic, Light, Dark, Aurora) and accent colour, saved
for that person. The menu under a person's name opens this tab. Choosing
Aurora lights up the whole page with northern lights while you preview it,
before you save.

## Old addresses

`/keys` redirects to `/settings/keys`, `/mcp-setup` to `/settings/mcp`,
`/appearance` to `/settings/appearance`, `/agents` to `/settings/agents` and
`/workers` to `/settings/workers`. The key forms still post to `/keys`,
`/keys/{id}/rotate` and `/keys/{id}/revoke`, and come back to the tab; the form
for an agent user posts to `/settings/users/agents`; the appearance form still posts to `/appearance` and the one-click
MCP setup to `/mcp-setup/install`. The agent and context forms still post to
`/agents/...`, and the worker forms to `/workers/pairing-codes`,
`/workers/{id}/settings` and `/workers/{id}/revoke`, coming back to the
Workers tab. The REST API (`/api/v1/keys`, `/api/v1/users`, `/api/v1/agents`,
`/api/v1/workers/...`) and the worker program's addresses
(`/api/v1/worker/...`) did not change.
