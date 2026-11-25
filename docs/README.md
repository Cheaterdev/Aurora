# Aurora documentation

Aurora is a native issue tracker for people and AI agents: one program, one
SQLite data file, a REST API, an MCP endpoint, a built-in agent runner and an
extension system.

## Start here

**Run Aurora (operator):**

1. [install.md](install.md): build, first start, first owner, data folder, upgrade.
2. [configuration.md](configuration.md): every flag, variable and subcommand.
3. [operations.md](operations.md): checks, backups, restore, retention, TLS, service.
4. [agents.md](agents.md): register agents and run them.
5. [security.md](security.md): who can do what, and what to protect.

**Extend Aurora (extension author):**

1. [extension-guide.md](extension-guide.md): the step-by-step guide.
2. [extensions.md](extensions.md): the Extension API v1 reference.
3. [api.md](api.md) and [mcp.md](mcp.md): the REST and MCP references.
4. [git-extension.md](git-extension.md): the reference extension.
5. [webhooks.md](webhooks.md), [automations.md](automations.md): the no-code ways.

## Index

| Document | What is in it |
|---|---|
| [install.md](install.md) | What Aurora is, requirements, build, first start, data folder, backup, upgrade |
| [configuration.md](configuration.md) | One table of every option and variable; every subcommand with exit codes |
| [operations.md](operations.md) | `aurora check`, TLS and rate limits, password reset, backup and restore, retention, runner, crash tests, service |
| [agents.md](agents.md) | Agents, the runner, contexts, completion, troubleshooting |
| [api.md](api.md) | The REST API |
| [mcp.md](mcp.md) | The MCP endpoint and its tools |
| [extensions.md](extensions.md) | The Extension API v1 |
| [extension-guide.md](extension-guide.md) | Writing an extension, with the sample extension |
| [webhooks.md](webhooks.md) | Webhooks: deliveries, signatures, retries, the log |
| [automations.md](automations.md) | Rules that start agents or call tools without code |
| [dashboards.md](dashboards.md) | Declarative dashboards |
| [git-extension.md](git-extension.md) | The git integration extension |
| [security.md](security.md) | Threat model, secrets, TLS, limits |

## State of this documentation

The documents are being rewritten as one set. Done and checked against the
code: this file, `install.md` and `configuration.md`. Not yet written:
`agents.md`, `security.md`, `extension-guide.md`. The API and MCP references
(`api.md`, `mcp.md`) have not yet been checked for completeness, and the
older documents may differ in style or overlap. Links to the three missing
files work once they exist.

## Examples that were run

Every command line and HTTP example in `install.md` and `configuration.md` was
run against a build of this repository on the reference machine: Windows 11
(x64), a release build, a scratch server on `127.0.0.1` and a scratch data
folder. Commands were run from Git Bash and PowerShell.

| Document | Example | Run on | Platform | Result |
|---|---|---|---|---|
| install.md | `aurora --help` | 2026-11-25 | Windows 11 | as written |
| install.md | `GET /health` | 2026-11-25 | Windows 11 | as written (`schema_version` 32) |
| install.md | `POST /api/v1/setup`, then again | 2026-11-25 | Windows 11 | `201`, then `409 {"error":"setup is already done"}` |
| install.md | `POST /api/v1/auth/sign-in` | 2026-11-25 | Windows 11 | `200`, sets `aurora_session` |
| install.md | `aurora backup` | 2026-11-25 | Windows 11 | as written |
| configuration.md | `aurora check` (exit 0), `check` on a missing file (exit 2) | 2026-11-25 | Windows 11 | as written |
| configuration.md | `aurora restore`, repeated (exit 1) | 2026-11-25 | Windows 11 | as written |
| configuration.md | `aurora recover`, `compact`, `reset-password --password-stdin` | 2026-11-25 | Windows 11 | exit 0, output as described |
| configuration.md | unknown flag prints the usage, exit 1 | 2026-11-25 | Windows 11 | as written |
| install.md | build on Linux and macOS (bash commands) | not run | Linux, macOS | not run on the reference machine: only Windows is available |
| install.md | `aurora service install` | not run | Windows, systemd | not run on the reference machine: it needs an administrator prompt and changes the machine |
| install.md | browser `/setup` page | not run | any | needs a person to look at it |
