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
6. [validation.md](validation.md): have the server check an agent's work.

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
| [settings.md](settings.md) | The Settings page: Network, Access, Users, API keys, MCP and Appearance tabs, who can open each, and the old addresses |
| [operations.md](operations.md) | `aurora check`, TLS and rate limits, password reset, backup and restore, retention, runner, crash tests, service |
| [agents.md](agents.md) | Agents, the runner, contexts, completion, troubleshooting |
| [api.md](api.md) | The REST API |
| [mcp.md](mcp.md) | The MCP endpoint and its tools |
| [artifacts.md](artifacts.md) | Artifacts: revisions, viewers, approval, limits, retention, where the files live and backup |
| [extensions.md](extensions.md) | The Extension API v1 |
| [extension-guide.md](extension-guide.md) | Writing an extension, with the sample extension |
| [webhooks.md](webhooks.md) | Webhooks: deliveries, signatures, retries, the log |
| [automations.md](automations.md) | Rules that start agents or call tools without code |
| [workflows.md](workflows.md) | Agent workflows: the stored definition and what is refused |
| [dashboards.md](dashboards.md) | Declarative dashboards |
| [gates.md](gates.md) | Execution gates: every rule that stops a run or a workflow link, and the gate interface |
| [inbox.md](inbox.md) | The attention inbox: the kinds of open decision, how each one is resolved, acting from the inbox, assignment, deferral and history |
| [import.md](import.md) | `aurora import-plan` and `aurora import`: moving a project in from It's a Plan or a bundle file |
| [validation.md](validation.md) | Validation: test definitions, the workflows that require them and their triggers, runs and task states, the gate on integration, what agents are told, output, and a sample policy. A definition runs on the server |
| [review.md](review.md) | Code review: reviews, states, who may decide, comments, the agent reviewer, the approval gate on integration and its override, calls and events |
| [version-control.md](version-control.md) | Version control: the provider interface, a task's change and revisions, the Changes tab, integration with its setting and gate, events, limits, and writing another provider |
| [git-extension.md](git-extension.md) | The git integration extension |
| [security.md](security.md) | Threat model, secrets, TLS, limits |
| [nas.md](nas.md) | Running on a Linux NAS: building the Linux program on a Windows PC, the container image, Unraid, backups and restore, one-command updates with rollback |
| [workers.md](workers.md) | Remote workers: running agents on another machine (a Windows PC) for the server, pairing, the Workers page, start with Windows, troubleshooting, security |
| [remote-workers-design.md](remote-workers-design.md) | The design of remote workers, with which parts are built |

## State of this documentation

`install.md`, `configuration.md`, `agents.md`, `security.md`,
`extension-guide.md` and this file were written as one set and checked against
the code. `api.md` and `mcp.md` have a route and tool index with the
permissions, and sections on errors, request ids, pagination, rate limits and
versioning; tests fail when either file and the server disagree about which
routes and tools exist. `operations.md`, `extensions.md`, `webhooks.md`,
`automations.md`, `dashboards.md` and `git-extension.md` were written feature
by feature; they are accurate but longer and more detailed, and they overlap
the newer files in places. `api.md` is long (it is a reference); search it by
the route headings or use the index at the top.

## Examples that were run

Every command line and HTTP example in `install.md`, `configuration.md`,
`agents.md`, `security.md` and `extension-guide.md`, and the tool calls in
`mcp.md`, was run against a build of this repository on the reference machine:
Windows 11 (x64), a release build, scratch servers on `127.0.0.1` (one with
TLS and a low rate limit, using a self-signed certificate) and scratch data
folders, deleted afterwards. Commands were run from Git Bash and PowerShell.
Outputs shown in the documents are shortened and use the sample project key
`DEMO`; ids, times and keys differ on every run. Where a document gives a
program path (`D:/tools/fake_agent.exe`) it stands for the path on your machine.
The examples in the older documents (`operations.md`, `webhooks.md`,
`automations.md`, `dashboards.md`, `git-extension.md`, `extensions.md`) were not
all re-run in this pass; the ones that are listed below were.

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
| configuration.md | `backup`, `restore`, then `compact` and `reset-password` on the restored copy | 2026-11-25 | Windows 11 | exit 0; no "did not shut down cleanly" warning in the log |
| agents.md | register an agent with `create_key`; assign a card to it | 2026-11-25 | Windows 11 | run `succeeded`, comment added by the agent, `cost_micros` 20000 |
| agents.md | `POST /agents/{id}/runs` with `Idempotency-Key`; second run queued; `GET /queue`; cancel a queued run | 2026-11-25 | Windows 11 | as written |
| agents.md | usage limit hit (`--stderr`), budget stop (`max_run_seconds`) | 2026-11-25 | Windows 11 | `canceled` with `limit_hit` / `budget_stop` as written |
| agents.md | prompt template: `PUT .../templates`, `prompt-preview`, a bad variable | 2026-11-25 | Windows 11 | as written |
| agents.md | context, context rules, run with `context_name`, mention starts a run | 2026-11-25 | Windows 11 | as written |
| agents.md | completion policy refusal (`409`), confirmation (`422`, `409`, `confirm`) | 2026-11-25 | Windows 11 | as written |
| agents.md | server killed with `taskkill /F` during a run, then restart | 2026-11-25 | Windows 11 | agent gone at once; run `interrupted`, card commented and moved back |
| agents.md | the Claude Code registration example | not run | any | not run on the reference machine: needs the `claude` program and a paid model account |
| agents.md | Linux and macOS containment | not run | Linux, macOS | not run on the reference machine: only Windows is available |
| security.md | TLS (self-signed certificate): HSTS header, `__Host-aurora_session` cookie, plain HTTP to the TLS port | 2026-11-25 | Windows 11 | as written |
| security.md | CSRF header on a cookie write; `read` key refused; registered agent `403` list; extension `403` | 2026-11-25 | Windows 11 | as written |
| security.md | rate limits: sign-in lock (`429`, `Retry-After: 900`), `--api-rate-per-key 5` | 2026-11-25 | Windows 11 | as written |
| security.md | webhook to `localhost` saved and refused when sent; `http` to another host refused at save | 2026-11-25 | Windows 11 | as written |
| extension-guide.md | list permissions, register, `GET /extensions/self`, read events, comment with a request id | 2026-11-25 | Windows 11 | as written |
| extension-guide.md | `sample_extension --once`, run twice | 2026-11-25 | Windows 11 | `handled 1 events`, then `handled 0 events`; one comment |
| extension-guide.md | disable, enable, update (same version `409`), rotate key, delete | 2026-11-25 | Windows 11 | as written |
| extension-guide.md | dashboard shipped by an extension, `validate` with a bad field; the automation rule | 2026-11-25 | Windows 11 | as written |
| api.md | error bodies and statuses, `Idempotency-Key` repeat and mismatch, pagination clamp | 2026-11-25 | Windows 11 | as written |
| api.md | the route index: each route probed with an owner key, a registered agent's key, an extension's key, a `read` key and no key | 2026-11-25 | Windows 11 | the Who and Extension columns follow the answers |
| mcp.md | `tools/list` (48 tools); the `get_project`, `list_issues`, `create_issue`, `update_issue`, `move_issue`, `add_comment`, `link_issues` and `update_document` calls | 2026-11-25 | Windows 11 | as written; a stale `base_revision` gave an error result |
| mcp.md | **Connect**, the downloaded script and the browser sign-in, with Claude Code 2.1.337 | 2026-12-26 | Windows 11 | as written; Codex got its entry but was not started, VS Code and Gemini CLI were not run |
| git-extension.md | the whole document | not run | any | not run in this pass: needs the `aurora-git` program and a signed GitHub delivery; it was checked by its own tests |
| install.md | build on Linux and macOS (bash commands) | not run | Linux, macOS | not run on the reference machine: only Windows is available |
| install.md | `aurora service install` | not run | Windows, systemd | not run on the reference machine: it needs an administrator prompt and changes the machine |
| install.md | browser `/setup` page | not run | any | needs a person to look at it |
| workers.md | `aurora-worker --help` and `--version` | 2026-12-18 | Windows 11 | as written |
| workers.md | pairing, `run`, `install`, `status`, `uninstall`, a run on a worker | not run | Windows | not run for this document: needs a paired PC and a person; the commands and texts were checked against the source |
