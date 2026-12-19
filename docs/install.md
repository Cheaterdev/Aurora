# Install and first start

Aurora is a native issue tracker for people and AI agents. In short:

* One Rust program (`aurora`) and one SQLite data file.
* Pages are rendered on the server, with a little JavaScript.
* A REST API (`/api/v1`) and an MCP endpoint give agents the same data.
* A built-in runner starts agent programs on your machine for a card.
* Extensions are separate programs that talk to the Extension API.

Next: [configuration.md](configuration.md) for every option,
[agents.md](agents.md) to run agents, [operations.md](operations.md) for
backups, checks and running as a service.

## Requirements

* Windows 10 or later, Linux, or macOS. Windows does not need WSL.
* The Rust toolchain, edition 2024 (Rust 1.85 or newer), from <https://rustup.rs>.
* A C compiler for the bundled SQLite: the Visual Studio Build Tools (the
  "Desktop development with C++" workload) on Windows, `build-essential` or
  `gcc` on Linux, the Xcode command line tools on macOS.
* `git`, if agents work in working copies of a repository.
* Local disk. The data file must not be on a network share or in a cloud-synced
  folder (OneDrive, Dropbox, ...). The server refuses to start there unless you
  pass `--allow-unsafe-location`, which is for development only.

## Build from source

Windows (PowerShell):

```powershell
git clone <repository url> Aurora
cd Aurora
cargo build --release
.\target\release\aurora.exe --help
```

Linux and macOS (bash):

```bash
git clone <repository url> Aurora
cd Aurora
cargo build --release
./target/release/aurora --help
```

The binary is `target/release/aurora` (`aurora.exe` on Windows). If you set
`CARGO_TARGET_DIR`, it is in that folder instead. Nothing else is needed at run
time: copy the one file where you want it. The release build also builds
`aurora-git`, the git extension (see [git-extension.md](git-extension.md)).

Check the build with `cargo test` if you want to. The examples under
`crates/aurora/examples/` build with `cargo build --release --examples`.

## First start

```powershell
.\target\release\aurora.exe --db D:\aurora-data\aurora.db --port 8787
```

```bash
./target/release/aurora --db ~/aurora-data/aurora.db --port 8787
```

The parent folder must exist. The server creates the data file, runs the
migrations and listens on `127.0.0.1:8787`. Check that it is up:

```bash
curl -i http://127.0.0.1:8787/health
```

```text
HTTP/1.1 200 OK
content-type: application/json

{"status":"ok","schema_version":32,"version":"0.1.0"}
```

The `schema_version` and `version` in your answer depend on your build.

### Create the first owner

While the database has no user, every page redirects to `/setup`. Open
`http://127.0.0.1:8787/setup` in a browser, enter a name and a password and
press "Create owner". You are signed in afterwards. The owner is the only
account that can add other people and set the server up; see
[security.md](security.md) for roles.

The same step over HTTP (the body is read from a file to avoid shell quoting;
the password is an example, choose your own):

```bash
echo '{"name":"ada","password":"correct horse battery"}' > setup.json
curl -i -X POST http://127.0.0.1:8787/api/v1/setup \
  -H 'Content-Type: application/json' --data @setup.json
```

```text
HTTP/1.1 201 Created

{"id":1,"name":"ada","kind":"human","role":"owner","disabled":false}
```

The same call a second time is refused: setup works once, while there is no
user. Sign in with `POST /api/v1/auth/sign-in` and the same body; the answer
sets the `aurora_session` cookie. Scripts and agents use API keys instead (see
below).

Stop the server with Ctrl+C (or SIGTERM). It finishes what it is doing, closes
the database and removes the `.running` marker.

### API keys

Open **Settings** in the sidebar, tab **API keys** (`/settings/keys`; the old
address `/keys` redirects there). A key acts as one user and has the scope
`write` or `read` (look only).

* The owner creates agent users there, creates keys for any person or agent,
  and rotates or revokes them. A member opens Settings too, but sees only the
  API keys and Appearance tabs and manages only their own keys. Agent users
  cannot open Settings.
* Each key is listed with its first characters, scope and last use.
* The secret is shown once, in the answer to "Create key" or "Rotate"; only its
  hash is stored. If it is lost, rotate the key.
* Below a new secret the page shows how to connect a client (see
  [mcp.md](mcp.md)).

Agents that Aurora starts itself need no key from you: each run gets its own.
The same actions are in the REST API (`/api/v1/users`, `/api/v1/keys`).
The owner's list of users is the **Users** tab; every tab is described in
[settings.md](settings.md).

## The data folder

Everything lives next to the database file you gave with `--db`. With
`--db D:\aurora-data\aurora.db`:

| Path | What it is | Back it up |
|---|---|---|
| `aurora.db` | the database: cards, comments, events, users, keys (as hashes), agents | yes |
| `aurora.db-wal`, `aurora.db-shm` | SQLite's write-ahead log and shared memory; never copy the database file without them while the server runs | use `aurora backup` |
| `aurora.db.running` | a marker that exists while a server has the file open; a leftover one after a crash makes the next start run the full integrity check | no |
| `aurora.db.backups/` | backups: `aurora-backup-<UTC time>/` folders (full) and `aurora-v<n>-<UTC time>.db` files (taken before a migration). Change the place with `--backup-dir` | copy it off the machine |
| `transcripts/` | the recorded output of runs, one `<run id>.log` each (sensitive; see [security.md](security.md)) | included in `aurora backup` |
| `contexts/` | one folder per agent context, where a run that continues a context starts | no (can be rebuilt) |
| `worktrees/` | working copies of runs that use git (see [agents.md](agents.md)) | no: they are checkouts; the branches live in your repository |
| `aurora-service.log` | on Windows, why the service stopped (only when run as a service) | no |

Only the database folder is needed to move to a new machine: take a backup,
copy the backup folder, run `aurora restore` there.

## Back up

```powershell
.\target\release\aurora.exe backup --db D:\aurora-data\aurora.db
```

```bash
./target/release/aurora backup --db ~/aurora-data/aurora.db
```

```text
Backup written to aurora.db.backups\aurora-backup-20261125T085250Z and verified (schema version 32, 47 tables, 40 rows, 0 files)
```

It is safe while the server runs. Take one regularly with
`--backup-every-hours 24` and copy the backup folder to another machine.
Restore, recover and the other backup rules are in
[operations.md](operations.md#aurora-backup-aurora-restore-and-aurora-recover).

## Upgrade

Migrations only go forward. To upgrade:

1. Take a backup (`aurora backup`) and stop the server.
2. Build or download the new binary and replace the old one.
3. Start it with the same options.

On start the server compares the schema version of the file with its own. If
the file is older it first writes a verified copy of the database to the backup
folder (`aurora-v<old version>-<UTC time>.db`; the newest ten are kept), then
runs the migrations. If the file is newer than the binary, the server refuses
to start: use a newer binary, or restore a backup made by an older one. There
is no downgrade.

## Run as a service

`aurora service install` makes the server start at boot and restart after a
failure, on Windows (a service) and Linux (a systemd unit). Environment
variables are not saved, so give settings as flags. See
[operations.md](operations.md#running-as-a-service). This was not run on the
reference machine, see the table in [README.md](README.md).

## Before you expose it

The default is plain HTTP on localhost. Before you listen on another address,
read [security.md](security.md) and set up TLS (`--tls-cert`, `--tls-key`) or a
reverse proxy, and set the public address people use: `--public-url`, or
**Settings › Network** (the flag wins over the saved address).
