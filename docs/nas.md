# Running Aurora on a NAS

Aurora runs on a Linux NAS as a single static program. This page covers
building that program on a Windows PC, packing it into a container image on
the NAS and running it there. The examples use Unraid; any Docker host works
the same way with its own paths.

## Building for Linux

`scripts/build-linux.ps1` builds the Linux x86_64 program on Windows, without
WSL or Docker. It uses [Zig](https://ziglang.org) as the C compiler and linker
through `cargo zigbuild`, and links against musl, so the result has no library
dependencies and runs on any x86_64 Linux.

### What you need

* Rust from <https://rustup.rs>.
* The musl target: `rustup target add x86_64-unknown-linux-musl`.
* cargo-zigbuild: `cargo install --locked cargo-zigbuild`.
* Zig, unpacked into `D:\tools\zig` (either `zig.exe` directly there or in one
  subfolder such as `D:\tools\zig\zig-x86_64-windows-0.17.1`), or anywhere
  else and passed with `-ZigDir`.

The script installs nothing. If a piece is missing it stops and says what to
install.

### Running it

From the repository folder in PowerShell:

```powershell
.\scripts\build-linux.ps1
```

If scripts are blocked on your machine, run it as
`powershell -ExecutionPolicy Bypass -File .\scripts\build-linux.ps1`.

The script:

1. exports the commit with `git archive` into a fresh build folder, so
   uncommitted changes and local files never end up in the program;
2. builds it with
   `cargo zigbuild --release --target x86_64-unknown-linux-musl -p aurora --bin aurora -j 2`,
   with `CARGO_TARGET_DIR` inside the build folder;
3. checks the ELF header: the file must be a 64-bit x86_64 Linux executable;
4. builds the [worker](workers.md) for Windows from the same export
   (`cargo build --release -p aurora-worker`) and copies both to the output
   folder, as `aurora-<short sha>-linux-x86_64` and
   `aurora-worker-<short sha>-windows-x86_64.exe`, each with its `.sha256`
   file beside it;
5. deletes the build folder, also when the build failed.

At the end it prints the output path and the SHA-256 checksum. The checksum
file uses the `sha256sum` format, so on the NAS
`sha256sum -c aurora-<short sha>-linux-x86_64.sha256` checks the copy.

A build takes a while: it starts from an empty build folder every time and uses
two jobs to keep the PC usable.

### Options

| Option      | Default                 | Meaning                                                  |
|-------------|-------------------------|----------------------------------------------------------|
| `-Commit`   | `HEAD`                  | Commit, tag or branch to build.                          |
| `-BuildDir` | `D:\aurora-build\linux` | Scratch folder. Must not exist yet; deleted afterwards.  |
| `-OutDir`   | `D:\aurora-build\out`   | Where the program and its `.sha256` file go.             |
| `-ZigDir`   | `D:\tools\zig`          | Folder holding `zig.exe`, directly or in one subfolder.  |

Example: `.\scripts\build-linux.ps1 -Commit v0.2.0 -OutDir E:\releases`.

## Running the tests on the NAS

The Linux parts of Aurora (process containment, finding leftover agent
processes through `/proc`, working copies, stopping on a signal, the database
location check) only run on Linux. `scripts/build-linux-tests.ps1` builds the
whole test suite for Linux on the PC, as a folder that runs on the NAS without
a compiler, the source or git.

### Building the bundle

It needs the same tools as [Building for Linux](#building-for-linux). From the
repository folder in PowerShell:

```powershell
.\scripts\build-linux-tests.ps1
```

It exports the commit, builds every test program of the workspace, the server
program and the examples the tests start, and writes the folder
`D:\aurora-build\out\aurora-tests-<short sha>`:

| Name            | What it is                                                    |
|-----------------|---------------------------------------------------------------|
| `run-tests.sh`  | Runs the tests and writes the report.                         |
| `tests.txt`     | The test programs, one per line.                              |
| `needs-git.txt` | The tests that need `git`; skipped when git is not installed. |
| `commit.txt`    | The commit the bundle was built from.                         |
| `tests/`        | The test programs.                                            |
| `tree/`         | The server program, the examples and the files tests read.    |

The tests were compiled with Windows paths in them. The script rewrites those
to `/tmp/aurora-tests/...`, and `run-tests.sh` makes `/tmp/aurora-tests` a link
to the bundle's `tree` folder, so the bundle can sit in any folder. Two bundles
cannot run at the same time.

The options are those of `build-linux.ps1` (`-Commit`, `-BuildDir`, `-OutDir`,
`-ZigDir`); the default build folder is `D:\aurora-build\linux-tests`, and its
full path must be at least 17 characters of plain ASCII. The build takes much
longer than the program alone, and the bundle is large (a few gigabytes): every
test program carries the whole server.

### Copying and running it

Put the bundle on the pool, not under `/mnt/user` and not on the flash drive
(`/boot` cannot run programs). The tests write their databases and files under
the bundle's `work` folder, so they test the same disk the server uses, and
never touch `/mnt/cache/appdata/aurora`. From PowerShell on the PC (`tower` and
`61a563a` as in [Install on the NAS](#install-on-the-nas)):

```powershell
scp -r D:\aurora-build\out\aurora-tests-61a563a root@tower:/mnt/cache/appdata/
```

Then in an SSH session on the NAS:

```bash
cd /mnt/cache/appdata/aurora-tests-61a563a
sh run-tests.sh --list
sh run-tests.sh
```

`--list` runs nothing; it prints every test program and its tests, which shows
that the programs start on this machine. Without it, every program runs in turn,
one line each on screen (`ok` or `FAILED`), and the whole output goes into
`report-<UTC time>.txt` in the bundle folder. The report starts with the
machine, the user, the file system and the git version, and ends with a summary
of the failed programs and of the tests skipped for want of git. The exit code
is 0 when everything passed, 1 when something failed, 2 when the bundle could
not start.

* `sh run-tests.sh aurora.containment aurora.graceful_stop` runs only those
  programs (names as in `tests.txt`).
* `sh run-tests.sh --report /path/file.txt` writes the report elsewhere.
* A program that runs longer than 30 minutes is stopped and counts as failed.
* After a clean run the `work` folder is deleted; after a failure it is kept,
  with the databases and logs of the failed tests, until the next run.

Unraid's SSH session is `root`, so the tests run as `root`; the container runs
the server as uid 99. The report's `user:` line shows who ran it.

Send the report file back; each failure becomes its own piece of work. Delete
the bundle folder afterwards (`rm -rf /mnt/cache/appdata/aurora-tests-61a563a`)
and the link (`rm /tmp/aurora-tests`).

## The container image

`deploy/Dockerfile` packs the finished Linux program into a small Alpine
image. It compiles nothing: the program must already be built with
`scripts/build-linux.ps1`. The image is built on the NAS itself, from a folder
that holds only the Dockerfile, the program renamed to `aurora` and the
Windows worker of the same commit renamed to `aurora-worker.exe`. The server
offers that file to the owner on the Workers page.

What the image does:

* The program is `/usr/local/bin/aurora` and runs as the user `aurora`
  (uid 99, group `users`, gid 100), not as root. These are the ids Unraid
  gives its shares (`nobody:users`), so the files Aurora writes look like any
  other appdata.
* `/data` is the data folder (a volume) and port `8787` is exposed.
* It starts `aurora --db /data/aurora.db --host 0.0.0.0 --port 8787`. Every
  other setting comes from `AURORA_*` environment variables, exactly as in
  [configuration.md](configuration.md). The database, host and port are given
  as flags, and a flag wins over a variable, so `AURORA_DB`, `AURORA_HOST` and
  `AURORA_PORT` have no effect in the container; change the port with the
  host side of the port mapping instead.
* The entrypoint is `aurora` and the flags above are the default command, so
  `docker run ... localhost/aurora:latest backup --db /data/aurora.db` (or
  `restore`, `recover`, `check`, `reset-password`) runs a subcommand with the
  same image.
* Docker's health check calls `/health` every 30 seconds; the Docker tab and
  `docker ps` show the container as `healthy` once the server answers.
* `docker stop` sends SIGTERM; the server finishes what it is doing and closes
  the database. The commands below give it 60 seconds for that.

**Agents do not run in this image.** It holds Aurora and nothing else: no
`git` and no agent programs (Claude Code, Codex and so on). The server, the
pages, the API, MCP, automations, webhooks and backups all work, but an agent
run started here fails because its program is not found. Run agents on a PC
that reaches this server over the API or MCP. If agents are to run on the NAS
some day, that needs its own image with `git` and the agent programs in it.

The image name is `localhost/aurora`. The `localhost/` part keeps Docker and
Unraid from ever pulling a stranger's image of the same name from Docker Hub:
the image only exists where you built it.

## Where the data lives on Unraid

**The database goes on a pool disk: `/mnt/cache/appdata/aurora`, never a path
under `/mnt/user`.** `/mnt/user` is Unraid's merged view of all disks (the
`shfs` FUSE file system). SQLite needs working file locks, shared memory for
its write-ahead log and an `fsync` that really reaches the disk; through the
FUSE layer those are slower and not reliable enough, and the mover can move
files underneath a running database. Aurora cannot detect `/mnt/user` itself
(on Linux it does not test for network or FUSE file systems), so nothing stops
you: use the pool path. If your pool is not called `cache`, use
`/mnt/<pool name>/appdata/aurora`, and set the `appdata` share to stay on that
pool (Unraid 6.12+: primary storage the pool, secondary storage none).

**Backups go to a second folder, on the array: `/mnt/user/backups/aurora`.**
It is mapped into the container as `/backups`, and `AURORA_BACKUP_DIR=/backups`
makes Aurora write its scheduled backups and the copies taken before a
migration there. A backup is written once into a new folder and then only
read, so the array is fine for it, and a failed pool disk does not take the
backups with it. `AURORA_BACKUP_EVERY_HOURS=24` takes one a day; 14 are kept
(`AURORA_BACKUP_KEEP`). The array is still the same machine: copy the backup
share somewhere else as well.

## Install on the NAS

The commands use `tower` for the NAS (Unraid's default host name) and
`61a563a` for the short commit of the program; use your own. SSH must be on
in Unraid (Settings, Management Access); Windows 10 and later have `ssh` and
`scp`.

### 1. Build the program on the PC

```powershell
.\scripts\build-linux.ps1
```

It prints the path, for example
`D:\aurora-build\out\aurora-61a563a-linux-x86_64`.

### 2. Copy it, the Dockerfile and the template to the NAS

From the repository folder in PowerShell:

```powershell
$sha = "61a563a"
ssh root@tower "mkdir -p /mnt/cache/appdata/aurora-image"
scp "D:\aurora-build\out\aurora-$sha-linux-x86_64" "D:\aurora-build\out\aurora-$sha-linux-x86_64.sha256" "D:\aurora-build\out\aurora-worker-$sha-windows-x86_64.exe" "D:\aurora-build\out\aurora-worker-$sha-windows-x86_64.exe.sha256" deploy\Dockerfile deploy\unraid-aurora.xml root@tower:/mnt/cache/appdata/aurora-image/
```

`/mnt/cache/appdata/aurora-image` is only the build folder of the image; the
data folder is `/mnt/cache/appdata/aurora`.

### 3. Build the image on the NAS

In an SSH session on the NAS (`ssh root@tower`):

```bash
cd /mnt/cache/appdata/aurora-image
sha256sum -c aurora-61a563a-linux-x86_64.sha256
cp aurora-61a563a-linux-x86_64 aurora
sha256sum -c aurora-worker-61a563a-windows-x86_64.exe.sha256
cp aurora-worker-61a563a-windows-x86_64.exe aurora-worker.exe
docker build -t localhost/aurora:61a563a -t localhost/aurora:latest .
```

`sha256sum -c` must print `OK`; if not, copy the file again. The build only
downloads the Alpine base the first time and takes a few seconds.

### 4. Create the folders and the container

```bash
mkdir -p /mnt/cache/appdata/aurora /mnt/user/backups/aurora
chown 99:100 /mnt/cache/appdata/aurora /mnt/user/backups/aurora
docker run -d --name aurora \
  --restart unless-stopped --stop-timeout 60 \
  -p 8787:8787 \
  -v /mnt/cache/appdata/aurora:/data \
  -v /mnt/user/backups/aurora:/backups \
  -e AURORA_BACKUP_DIR=/backups \
  -e AURORA_BACKUP_EVERY_HOURS=24 \
  -e AURORA_MAX_RUNS=4 \
  -e AURORA_PUBLIC_URL=http://tower:8787 \
  localhost/aurora:latest
```

Check it:

```bash
docker logs aurora
docker ps --filter name=aurora
curl -s http://127.0.0.1:8787/health
```

The log shows the server listening, and one warning that it listens on a
non-loopback address without TLS; that is expected until a reverse proxy is in
front (see below). After a minute `docker ps` shows `(healthy)`, and `/health` answers
`{"status":"ok",...}`.

### Or: the Unraid template

Instead of step 4's `docker run`, the container can be made from the Docker
tab, which also makes it editable there:

```bash
cp /mnt/cache/appdata/aurora-image/unraid-aurora.xml /boot/config/plugins/dockerMan/templates-user/my-aurora.xml
```

Then Docker tab, **Add Container**, pick **aurora** under
*Template*, check the paths and variables, **Apply**. The image must already
be built (step 3) and the folders made (the `mkdir` and `chown` of step 4).
The template sets the port, `/data` to `/mnt/cache/appdata/aurora`, `/backups`
to `/mnt/user/backups/aurora`, `AURORA_BACKUP_DIR`, `AURORA_PUBLIC_URL`,
`AURORA_BACKUP_EVERY_HOURS` and `AURORA_MAX_RUNS`. Other settings from
[configuration.md](configuration.md) are added with **Add another Path, Port,
Variable**. Use either the template or `docker run`, not both: two containers
must never open the same `/data`.

## First start and the owner

A new database has no user, and every page redirects to `/setup` until an
owner exists. Anyone who reaches the port can do that step, so do it right
after the first start: open `http://tower:8787/setup`, enter a name and a
password, press **Create owner**. The rest is as in
[install.md](install.md#create-the-first-owner): API keys, users and the
public address under **Settings** (see [settings.md](settings.md)).

If the owner password is lost, stop the container and set a new one with the
same image:

```bash
docker stop aurora
docker run --rm -it -v /mnt/cache/appdata/aurora:/data localhost/aurora:latest reset-password <user> --db /data/aurora.db
docker start aurora
```

## Reverse proxy and TLS

Inside the home network plain `http://tower:8787` works. Before Aurora is
reachable from anywhere else, put it behind HTTPS:

* Use the reverse proxy you already run on Unraid (Nginx Proxy Manager, SWAG,
  Traefik, Caddy). Forward a host name such as `aurora.example.com` to
  `http://<NAS address>:8787` and let the proxy get and renew the certificate.
* Set `AURORA_PUBLIC_URL` to the `https://` address people use, or save it in
  **Settings › Network** (the variable wins when both are set). With it the
  session cookie is marked `Secure` and agent runs are given the right address.
  People sign in again once after the change.
* If every request comes through the proxy, set `AURORA_TRUST_PROXY=1`, so
  sign-in and API rate limits see the real client address. Only then: with it
  on, a client that reaches port 8787 directly can choose its own address. To
  make the proxy the only way in, put both containers on one custom Docker
  network and drop the `-p 8787:8787` mapping.
* Serving TLS from Aurora itself (`AURORA_TLS_CERT`, `AURORA_TLS_KEY`) also
  works, with the files in `/data`, but the health check calls plain
  `http://` and then reports the container unhealthy, and a renewed
  certificate needs a restart. The proxy is the simpler choice on a NAS.

See [security.md](security.md) and
[operations.md](operations.md#secure-defaults-tls-cookies-rate-limits).

## Agents on the PC: a remote worker

Agents started by the container run inside it, on the NAS, without your tools,
sign-ins or Windows builds. To run them on your Windows PC instead while the
server stays on the NAS, use a **worker**: the `aurora-worker` program on the
PC asks the server for runs and runs them there. The full guide is
[workers.md](workers.md); in short:

1. Give the server the address the PC reaches it at, in `AURORA_PUBLIC_URL`
   or in **Settings › Network**.
   The agents on the PC call the server's MCP endpoint at that address, and a
   server without it hands no runs to workers. Preferably the `https://`
   address of the reverse proxy above, with a certificate from a public
   authority.
2. On the PC, open **Settings › Workers** on the server, **Add worker**,
   download the worker there and paste the command the dialog shows into
   PowerShell. It pairs the PC and starts the worker whenever you sign in.
3. Place agents on the worker (`"placement": "worker"` and a `tool`) and give
   their projects a clone address (`repo_url`) the PC can reach.

With the plain `http://tower:8787` address of the home network, the command
carries `--allow-http`: the worker key and the run keys then cross the network
unencrypted. Agents not placed on a worker keep running in the container, so
`AURORA_MAX_RUNS` still limits those.

## Backups and restore

Besides the scheduled backups, take one by hand while the server runs:

```bash
docker exec aurora aurora backup --db /data/aurora.db
```

It goes to `/backups` (the container has `AURORA_BACKUP_DIR` set) and shows
up as `/mnt/user/backups/aurora/aurora-backup-<UTC time>/`.

To restore, stop the container and run the restore with the same image and
the same two folders:

```bash
docker stop aurora
ls /mnt/user/backups/aurora
docker run --rm \
  -v /mnt/cache/appdata/aurora:/data \
  -v /mnt/user/backups/aurora:/backups \
  localhost/aurora:latest restore /backups/aurora-backup-<UTC time> --db /data/aurora.db --force
docker start aurora
```

`--force` moves the current database and its files aside to `replaced-<time>`
instead of refusing; delete that once the restored state is confirmed. To take
the newest backup that still verifies, without picking one, use
`recover --db /data/aurora.db --from /backups --force` in place of
`restore ...`; it says how old the restored state is. Details are in
[operations.md](operations.md#aurora-backup-aurora-restore-and-aurora-recover).

To move to a new NAS, install the container there as above with an empty
`/data`, copy a backup folder into its backup share, and restore it.

## Updating with one command

Once the container runs (Install on the NAS, steps 1 to 4), later versions go
on with one PowerShell command from the repository folder on the PC:

```powershell
.\scripts\deploy-nas.ps1 -NasHost tower -User root -DryRun
.\scripts\deploy-nas.ps1 -NasHost tower -User root
```

### Before the first run

1. Set up an SSH key, so `ssh root@tower` logs in without a password (Unraid:
   paste the public key under Users, root, SSH authorized keys). The script
   stores no password; without a key ssh asks for it at every step, about ten
   times per update.
2. Copy `deploy\nas.config.example.json` to `deploy\nas.config.json` (git
   ignores that file) and edit it so it describes your container:

   | Setting | Meaning |
   |---|---|
   | `containerName` | the container's name, `aurora` |
   | `image` | the image name, `localhost/aurora` |
   | `buildDir` | where the program and the Dockerfile are copied on the NAS |
   | `dataDir` | the host folder mounted as `/data`; never under `/mnt/user` |
   | `backupDir` | the host folder mounted as `/backups`; may be empty for none |
   | `hostPort` | the NAS port mapped to the container's 8787 |
   | `env` | the `AURORA_*` variables of the container |

   The new container is created from these settings, not copied from the old
   one, so anything set on the old container by hand must be in this file
   too. Values must not contain quotes, backslashes or line breaks.

### What it does

1. Refuses to run when `dataDir` is under `/mnt/user`.
2. Builds the program and the worker with `build-linux.ps1` (or uses
   `-Binary <file>`, which needs its `.sha256`, and the worker of the same
   commit with its own, in the same folder). The new image tag is the program's short
   commit, `localhost/aurora:<short sha>`.
3. Checks that the container runs, that its `/data` is `dataDir` (and not
   under `/mnt/user`), and that no `<name>-previous` container is left over.
4. Copies both programs, their checksums and the Dockerfile to `buildDir`,
   checks the checksums there and builds the image.
5. Runs `aurora backup` inside the running container and requires the
   "verified" message.
6. Stops the container (60 seconds to finish), renames it to
   `<name>-previous` and starts a new one from the new image with the same
   `/data`.
7. Polls `/health` on the NAS for up to 60 seconds. It must answer
   `status: ok` with the version from `Cargo.toml` at that commit (or
   `-Version`), and the container must run the new image.
8. On success it tags the new image `latest`, removes `<name>-previous` and
   deletes all but the newest three image tags.

If anything fails before step 6, the running container is untouched. If step 6
or 7 fails, the script prints the new container's last log lines, removes it,
renames `<name>-previous` back, starts it, says which version runs again and
exits with 1. The new image stays on the NAS to look at. If even the rollback
fails, it prints the two commands that bring the previous container back.

`/health` reports the version number, not the commit, so two builds of the
same version look the same there; the image check in step 7 tells them apart.

`-DryRun` prints every command, on the PC and on the NAS, and runs none. The
rollback commands are printed too, after the health check.

A container made with the Unraid template is replaced by one made with
`docker run`. It keeps running and shows in the Docker tab, but the template
no longer edits it; change `nas.config.json` instead.

### Testing the script without a NAS

```powershell
.\scripts\deploy-nas-test.ps1
```

runs the script against a temporary folder with stand-ins for `ssh` and `scp`
(`scripts\fake-nas`) and checks the order of the steps, the rollback when
`/health` fails or reports another version, the stop before any change when
the backup is not verified or the checksum is wrong, the `/mnt/user` refusals
and the dry run.
