# Version control

How Aurora works with source control: the provider interface, a task's
change and its revisions, the Changes tab, and integrating a change into the
project's base branch. The sections from "How the inventory was made" to
"Outside the product" list every place git runs or is assumed; they were
taken before the git code moved behind the interface, so the "Who calls it"
rows now go through the trait methods named in "The provider interface".

## Concepts

* **Provider.** The code that talks to one kind of source control, behind
  the interface `aurora_exec::vcs::Provider`
  (`crates/aurora-exec/src/vcs/mod.rs`). Git is the only provider: the `Git`
  type (`crates/aurora-exec/src/git`, the trait implementation in
  `provider.rs`). The runner, a worker, the project settings, the Changes tab
  and integration call it only through the trait.
* **Working copy.** The folder a run works in: a git worktree on its own
  branch `aurora/<KEY>-<n>-run<id>`, made from the project's base branch (see
  "Working copies" in [operations.md](operations.md) and the working folder in
  [agents.md](agents.md)).
* **Change.** The work of one task, kept by Aurora whatever the provider:
  `{task, project, provider, identifier, state}`. A task has at most one
  change being worked on.
* **Revision.** One state of a change: the provider's revision id (for git, a
  commit), written once and never changed.
* **States** of a change: `open` (revisions are being added), `published`
  (no operation publishes yet), `integrated` (joined into the base branch)
  and `abandoned` (no operation abandons yet). `open` may become `published`;
  `open` and `published` may become `integrated` or `abandoned`, which are
  final.

### How a run becomes a revision

1. A run on a task gets a working copy made by `Provider::prepare` from the
   project's base branch.
2. The agent works and commits in it.
3. When the run ends, the runner (or a worker's report) asks
   `Provider::changes` what changed. If the head moved past the base, the
   head is written as a new revision of the task's change, in the transaction
   that ends the run; a task with no change being worked on gets a new
   `open` change first. Uncommitted work alone adds nothing.
4. A working copy with changes is kept; a clean one is released.

The details are in "A task's change" below.

Every tracked file (`git ls-files`, so `target/` and `.temp` files are out) was
searched for running git (`"git"`, `Command::new(... git`, `GIT_*`, `.git`,
`worktree`), for calls of the `aurora_exec::git` methods (`check_repository`,
`check_branch`, `sync_clone`, `resolve_base`, `create_worktree`, `inspect`,
`remove_worktree`, `scrub`, `lock_repo`), and for code that assumes a git
layout without running git (`worktrees/`, `aurora/` branch names, `branch`,
`base_commit`, `base_ref`, `repo_path`). Each hit was read.

Result: **product code runs git in exactly one place**, the `Git` type in
`crates/aurora-exec/src/git`. Everything else either calls that type, stores
what it returned, or assumes git's shape (a branch per run, a commit SHA as
the base, a worktree folder, git commands shown to a person).

## Where git runs

| Place | What it does | Operation |
|---|---|---|
| `aurora-exec/src/git/mod.rs` `Git::run` / `Git::ok` | Starts `git` (or `AURORA_GIT`) with an argument vector, a 60 s limit, capped output, `GIT_TERMINAL_PROMPT=0`, `GIT_OPTIONAL_LOCKS=0`, `LC_ALL=C` | all |
| `git/mod.rs` `check_repository` | `rev-parse --is-inside-work-tree`, `--show-toplevel`, `--verify HEAD` | check repository |
| `git/mod.rs` `check_branch` | `check-ref-format --branch`, `rev-parse --verify` of `refs/heads/<b>` or `refs/remotes/origin/<b>` | check base |
| `git/mod.rs` `sync_clone` | `clone --no-checkout` to `<name>.partial`, `update-ref` (detach HEAD, drop local branches), rename into place; or `remote set-url`, `fetch --prune`, `remote set-head --auto` | prepare (remote source) / fetch |
| `git/mod.rs` `resolve_base` | `symbolic-ref origin/HEAD`, `symbolic-ref HEAD`, then `main`, `master`; `rev-parse` to a SHA | prepare |
| `git/mod.rs` `create_worktree` | `worktree add -b <branch> <path> <base sha>`, serialised per repository (`lock_repo`); on failure `worktree remove --force`, `worktree prune`, `branch -D` | prepare |
| `git/mod.rs` `inspect` | `status --porcelain=v1 -z --untracked-files=all`, `rev-list --count base..HEAD`, `rev-parse HEAD`, `log -1 --format=%s`, `diff --name-only --no-renames -z base HEAD` | list changed files |
| `git/mod.rs` `remove_worktree` | `inspect`, `worktree remove` (no `--force`, retried), folder delete only for a clean `worktrees/<digits>`, `worktree prune`, `branch -D` | release |
| `git/platform/{windows,other}.rs` | Hides the console window, `-c core.longpaths=true` on Windows, `\\?\` prefixes, git's forward slashes, case-insensitive lock keys | (platform) |

## Who calls it

| Place | What it does | Operation |
|---|---|---|
| `aurora/src/gitwork/mod.rs` | Re-exports `aurora_exec::git`; turns an `Inspection` into the store's `RepoEvidence` | list changed files |
| `aurora/src/routes.rs` `check_repository_patch` | Project settings: checks `repo_path` (stores the canonical top folder) and `base_branch` | check repository, check base |
| `aurora/src/runs.rs` `check_base_branch` | Checks a per-run base branch override | check base |
| `aurora/src/runner/mod.rs` `make_worktree` | Makes the planned worktree, records base name and SHA (`set_worktree_base`) | prepare |
| `runner/mod.rs` `settle` | Inspects at run end; removes when clean, keeps with evidence otherwise; scrubs the repository path from errors | list changed files, release |
| `aurora-worker/src/copies.rs` `make` | Worker: `sync_clone` of the project's clone address into `repos/<KEY>`, then `create_worktree` in `worktrees/<run id>` | fetch, prepare |
| `copies.rs` `end_report` | Worker: inspect, then remove when clean; reports to the server | list changed files, release |
| `aurora-worker/src/job.rs` | Wires `copies` into a job (sync with a longer limit), passes the worktree and branch to `spawn` | prepare, release |
| `aurora-worker/src/tools.rs` | Runs `git --version` as one of the known tools a worker reports | (tool check) |

## Where a git shape is assumed without running git

| Place | Assumption |
|---|---|
| `aurora-exec/src/spawn.rs` | A run's working folder is its worktree; `AURORA_BRANCH` is set to the run's branch |
| `aurora-store/src/runs.rs` `branch_name`, `worktree_dir` | Branch `aurora/<KEY>-<n>-run<id>`, folder `<data>/worktrees/<run id>`, planned before git runs; columns `branch`, `base_ref`, `base_commit`, `worktree_state` |
| `aurora-store/src/outcome.rs` `RepoEvidence` | Evidence is a head commit, commit count, last subject, uncommitted and untracked counts |
| `aurora-store/src/areas.rs` | Changed paths of the latest run (from the inspection) are checked against an issue's declared areas |
| `aurora-store/src/remote_runs.rs` | A worker's report carries `base_ref` and `base_commit` |
| `aurora-store/src/workers.rs`, `pages/workers.rs` | Per-project clone addresses; credentials must stay on the worker |
| `aurora-store/src/invariants.rs` `runs.worktrees` | Start-up check that run rows and worktree state agree |
| `aurora/src/housekeeping.rs` | Lists `<data>/worktrees/` against the run rows and, through the provider, what each kept copy holds |
| `aurora/src/copies.rs` | Removes kept copies through the provider |
| `aurora-exec/src/git/cleanup.rs` | `status`, `ls-files`, `rev-list`, `merge-base`, rename to `<run id>.removing`, `worktree remove`, `update-ref -d` |
| `aurora/src/pages/project_settings_view.rs`, `view.rs` | Project settings say "git repository" and "base branch"; a kept run shows `git fetch` / `git switch` / `git merge --no-ff` and the cleanup page shows `git worktree remove` / `branch -D` / `worktree prune`, all as text a person runs |
| `aurora/examples/fake_agent.rs` | The test agent's `--commit` runs `git add -A` and `git commit` in its working folder |

## Outside the product

| Place | What it does |
|---|---|
| `crates/aurora-git` (extension) | Receives GitHub webhooks (push, pull request) and comments on / moves cards over the extension API. It never runs git and is not touched by this work. |
| Tests: `aurora-exec/src/git/tests.rs`, `aurora/tests/{containment,runner_crash,transcript_api,worktree_api}.rs`, `aurora-worker/tests/copies.rs` | Make real repositories with `git init`, `commit`, `branch`, `rev-parse`, `worktree list` for setup and checks |
| `scripts/build-linux.ps1`, `scripts/build-linux-tests.ps1` | `git rev-parse` and `git archive` to export the commit being built |
| `scripts/linux-tests/needs-git.txt`, `run-tests.sh` | The tests that need git, skipped where git is missing |
| `scripts/deploy-nas.ps1` | `git rev-parse` of the commit to deploy and `git show <tag>:Cargo.toml` for the version |

## The provider interface

`aurora_exec::vcs::Provider`. Plain types in and out, every method takes a
time limit, every method is safe to repeat (each method's documentation says
how), and revision ids (`RevisionId`) are the only references a caller stores.
Platform differences stay in the provider's own `platform` module, chosen at
build time; nothing in the interface is platform specific.

| Operation | Method | Today |
|---|---|---|
| Check a repository | `check_repository(repo, limit) -> PathBuf` | used (`check_repository`) |
| Check a base line | `check_base(repo, name, limit)` | used (`check_branch`) |
| Prepare a working copy for a run | `prepare(PrepareRequest, limit) -> Prepared { base_name, base }` | used (`resolve_base` + `create_worktree`, `sync_clone` for a `Source::Remote`) |
| List changed files | `changes(copy, base, limit) -> Changes` | used (`inspect`) |
| Diff between two revisions | `diff(copy, from, to, max_bytes, limit) -> Diff` | used (a task's changed files and diffs) |
| Fetch a revision | `fetch(source, Option<revision>, limit)` | used with `None` (a worker fetches the whole clone); fetching one revision is new |
| Publish | `publish(copy, branch, revision, limit) -> RevisionId` | new (Aurora never pushes today) |
| Start a copy at a revision | `prepare_at(request, revision, limit) -> Prepared` | used (a run that continues a change) |
| Compare histories | `contains(repo, revision, earlier, limit) -> bool` | used (integration) |
| Update | `update(copy, base, limit) -> Integration` | new |
| Read a line's newest revision | `tip(repo, name, limit) -> RevisionId` | used (integration) |
| Integrate | `integrate(repo, target, expected, revision, limit) -> Integration` | used (integration; a person may still merge by hand from the hint on the run page) |
| Detect conflicts | `conflicts(repo, ours, theirs, limit) -> Vec<Conflict>` | implemented; integrate finds conflicts itself |
| Release a working copy | `release(source, copy, branch, base, limit)` | used (`remove_worktree`) |
| Look into a kept copy | `held(repo, copy, branch, base, limit) -> Held` | used (Housekeeping) |
| Remove a kept copy | `set_aside(repo, copy, branch, base, keep_line, limit)`, then `finish_removal(repo, copy, branch, base, limit) -> branch kept` | used (after integration, and by the owner) |

`check_repository`, `check_base` and `release` are not in the card's list but
are used today, so the interface has them; otherwise the git code could not
move behind it without a side door.

`fetch` takes an optional revision: `None` is a worker's whole-clone fetch
(clone into the cache when missing, else fetch), a revision is also checked
to be present afterwards (fetched by id from the remote when no branch has
it). The git provider does not yet publish or update; those return
`ErrorKind::Unsupported` and change nothing.

Types: `RevisionId` (opaque, validated), `ChangedFile { path, status }` with
`FileStatus` (added, modified, deleted, renamed/copied with the old path, type
changed, untracked), `Conflict { kind, files }` (files sorted, never empty),
`ProviderError { kind, message }` with `ErrorKind` (missing, timeout, invalid,
not found, refused, stale, unavailable, failed, unsupported; timeout and
unavailable are retryable), `Changes`, `Diff`, `Integration` (integrated at a revision, or
conflicts and nothing changed), `Source` (local repository, or remote address
with a cache folder), `PrepareRequest`, `Prepared`.

### The git provider

* A call's `limit` is one deadline for every git command the call runs.
  Cleanup after a failed `prepare` (a half-made worktree and its branch) runs
  on its own time, so a call that ran out still leaves nothing behind.
* `prepare` accepts a repeat: when the copy at `path` is on `branch`, the
  branch is at the resolved base and the copy has no changes, it returns the
  same `Prepared`; anything else there is refused and left alone.
* `Changes` keeps what the old inspection had: `recorded` is the base-to-head
  file list, `unrecorded` the status list (untracked ones as
  `FileStatus::Untracked`); `changed_files`, `untracked`, `uncommitted` and
  `files` are derived from it, so `RepoEvidence` and a worker's report are
  unchanged.
* The per-repository lock, output caps, environment and error scrubbing stay
  inside the provider. Error kinds: a missing git is `Missing`, a timeout is
  `Timeout`, an existing folder or branch is `Refused`, a copy with work is
  `Refused` on release.
* `conflicts` and `integrate` touch no working copy
  (`crates/aurora-exec/src/git/integrate.rs`): conflicts come from `git
  merge-tree --write-tree --name-only -z` (only objects are written), each
  with its kind and every file involved. `integrate` works on a local branch
  (`refs/heads/<target>`), one at a time per repository:
  1. the work already in the branch (a repeat): the branch's revision;
  2. the branch checked out in any working tree of the repository, the main
     one included: `Refused`, nothing moved (that tree would fall behind its
     own branch);
  3. the branch not at `expected`: `Stale`;
  4. a branch behind the work moves forward to it; otherwise a merge commit
     (author and committer `Aurora`, both parents) is made from the
     merge-tree result, or the conflicts are returned and nothing changes;
  5. the branch moves with one `git update-ref <ref> <new> <expected>`, a
     compare-and-swap git applies through a lock file and a rename: a crash
     or a timeout leaves it old or new. A lock left by a killed git makes the
     call fail (`Failed`) with the branch where it was.

## A task's change

A task has a stored change that does not depend on the provider: the
`change` and `change_revision` tables (migration 78), written by
`aurora_store::changes`.

* A change is `{task, project, provider, identifier, state}`. `provider` is
  `git` (the only provider that makes working copies today), `identifier`
  the branch of the run that started the change, `state` one of `open`,
  `published`, `integrated`, `abandoned`. A task has at most one change that
  is `open` or `published`; `integrated` and `abandoned` are final, and the
  next run with work starts a new change.
* A revision is never changed once written: the provider's revision id (the
  commit the working copy ended on), the run that made it, the time the run
  ended, the number and list of files the run changed (at most 500) and the
  commit's subject. A run adds at most one revision; a change holds a
  revision id at most once.
* The only writer is the end of a run: when the runner or a worker settles a
  working copy that has changes and whose head moved past the base, the
  revision (and the change, when the task has none being worked on) is
  written in the transaction that settles the run, with its events. A run
  that left only uncommitted work adds nothing. A repeated or late settle of
  the same run writes nothing, because a working copy is settled once.
  `changes::set_state` moves a change between states for the operations
  that publish, integrate or abandon it; only integration calls it so far.
* Each run still gets its own branch, so the revisions of a change made by
  later runs are on those runs' branches, not on the change's identifier.
* Runs that ended before migration 78 have no change; nothing is backfilled.
* Read: `GET /projects/{key}/issues/{number}/change` and the MCP tool
  `get_change`, under the same access as the task (`issues.read` for an
  extension).

### Changed files and diffs

`crates/aurora/src/gitwork/diff.rs`, read only, through `Provider::diff` in
the project's repository on the server (`repo_path`; a local run's commits
are there because its worktree shares the repository).

* The files of a revision are its diff against the base its run started
  from; the diff of a pair is `from` (a revision of the change, or `base`:
  the base of `to`'s run) to `to`. `GET .../change/files`, `GET
  .../change/diff`, MCP `get_change_files`, `get_change_diff`, and the
  task's Changes tab (`/p/{key}/{number}/changes`, a plain GET form for the
  pair, a collapsible block per file without script).
* The provider finds moves (`--find-renames` for the file list, the line
  counts and the patch alike, so they agree); line counts come from
  `--numstat`, `null` for a binary file.
* Limits: the patch is asked for at most 2 MiB; one file's hunks over
  256 KiB, a binary file, and a file the cut falls in or after carry a note
  instead of text. The counts are never cut.
* Revisions never change, so a computed pair is kept in memory (the newest
  64 pairs, keyed by repository and both revision ids); errors are not kept.
* A worker's run has its commits on the worker only; its diff answers that
  the revision is not in the repository (`409`), and the tab says so.
* File text is returned as stored; the page escapes it (maud), and the API
  leaves escaping to whoever shows it.

Events (entity `change`, with the project; actor the agent's user at a run's
end), delivered to extensions with `issues.read`:

* `change.created` `{issue_id, number, provider, identifier, state}`
* `change.revision_added` `{issue_id, number, revision_id, revision, run_id, files_changed}`
* `change.state_changed` `{issue_id, number, from, to}`

They are not on the task's own activity list (`GET
/projects/{key}/issues/{number}/events` lists events of entity `issue`).

### Integrating a change

Joining a task's change into the project's base branch on the server.
Off by default and never started by Aurora itself. The store's half is
`aurora_store::integration` (migration 79), the whole request
`crate::gitwork::integrate` in the server (`integrate_logged` for a caller
with a request id of the request log: the API, MCP and the page).

**The flow.**

1. The owner turns on "allow integration" for the project: the Integration
   section of the project's settings, or `PUT /projects/{key}/integration`
   `{"allowed": true}`. The base branch must not be checked out in the
   repository (see "Checked-out target" below).
2. A run on a task commits work; the task's change gets a revision (see "A
   task's change").
3. A person, or a coordinator agent, asks to integrate the change (Aurora
   does it itself for a card that passed its [review](review.md)): the
   Integrate button on the task's Changes tab, `POST
   /projects/{key}/issues/{number}/change/integrate` with an
   `Idempotency-Key`, or the MCP tool `integrate_change` with a
   `request_id`. The request id is required everywhere.
4. The gates are asked; the provider joins the newest revision into the base
   branch, or finds conflicts and changes nothing.
5. The answer is recorded: the change becomes `integrated` with the branch's
   new revision, or stays open with the conflicting files. `GET
   .../change`, the MCP tool `get_change` and the Changes tab show the
   newest attempt.

**Who may ask.** A person (owner or member, with a key that may write), or a
registered agent with the role `coordinator` that works in the project
(`integration::may_integrate`, checked in the store's `begin`, so every
surface and a repeat alike). Any other agent and every extension get
`403`. The Integrate button is drawn only for someone who may, while the
setting is on and the change is worked on; otherwise the tab says why.

**Answers.** API: `200` `{integration}` (integrated, or conflict),
`409` `{error, blocks}` when a gate blocks it, `503` `{error, integration}`
when the provider failed. MCP: the attempt, or an error result with the
reason for a block or a failure. The page goes back to the tab after a
recorded attempt, and shows the reason above the button otherwise. A
repeat with the same request id answers as the first time (the request
log), a blocked one included, so a blocked repeat records no second gate
decision; a failed one is not kept and goes ahead again.

* **Setting.** A project allows it with "allow integration"
  (`project.allow_integration`, default off), changed by the owner only
  through `integration::set_allowed`; a `project.updated` event
  `{allow_integration}` records it.
* **Gate.** The operation `integrate` (subject: the change) goes through the
  execution gates. The gate `integration_setting` blocks it while the setting
  is off. The gate `review_approval` blocks it while the project requires
  review ("require review before integration", on by default) and the
  change's newest revision has no approval; the owner can override it for a
  revision (see [review.md](review.md)). A blocked attempt records only the gate's decision and changes
  nothing; "why is this blocked" on the task lists the block from then on,
  asked live, so it goes away once the setting is on.
* **Target.** The project's base branch, else the branch the run of the
  newest revision started from. The newest revision of the change is what is
  integrated. The project's repository must be on this server; a worker's
  revision is not there and fails as not found.
* **Checked-out target.** A branch that a working tree of the server's
  repository has checked out is never moved: moving it would leave that
  tree behind its own branch, and moving the tree with it cannot be done in
  one crash-safe step. The attempt is `failed` and says so. This is told
  beforehand: the Integration section of the project's settings (whether the
  switch is on or off; the target is the base branch, else the repository's
  default) and the task's Changes tab (while integration is allowed and the
  change is worked on) show a warning. To integrate, check out another branch
  in that folder or run `git checkout --detach` there, or give the project a
  separate clone that does not have the base branch checked out. The API and
  MCP carry no such warning.
* **No work left out.** The history of that revision must hold every earlier
  revision of the change (the provider's `contains`), else the attempt is
  `failed` and names the missing ones (see "Continuing earlier work" in
  [agents.md](agents.md)).
* **Repeat-safe by request id.** One attempt per change and request id
  (`change_integration`). A repeat of one integrated or stopped at a conflict
  answers as recorded; a repeat of one `pending` (cut off by a crash) or
  `failed` goes ahead again with the same attempt, without asking the gates
  again (the branch may have moved already). The provider answers a repeat
  with the branch's revision once it holds the work, so there is never a
  second merge.
* **Outcome**, recorded with its events in one transaction:
  integrated (the change becomes `integrated`; the attempt keeps the
  branch's new revision), conflict (the change stays open; the attempt keeps
  the files, at most 500), or failed (the attempt keeps the provider's
  message, the repository's folder scrubbed). A branch that moved between
  reading it and moving it is read again, up to three times.
* **Crash.** A kill after the branch moved and before the outcome is
  recorded leaves the attempt `pending` and the branch at its new revision;
  the same request finishes it (failpoints `integration_after_provider`,
  `integration_mid_finish`).

Events (entity `change`): `change.integrated` `{issue_id, number,
request_id, target, revision, result}` with `change.state_changed`, and
`change.conflicted` `{issue_id, number, request_id, target, revision,
files}`.

### Reviews

The whole review feature, its gate on integration and the owner's override
are described in [review.md](review.md); this section and the next two keep
the rules the store applies.

A review belongs to one revision of a change. People and agents are asked
to review it and record decisions: approve, request changes or reject, each
with an optional note.

* **Approvals never carry over.** A new revision starts a new review with
  no decisions. When a run adds a revision to a change whose newest review
  has reviewers, Aurora opens the new revision's review in the same
  transaction, with the same reviewers.
* **Only the current review takes decisions:** the review of the newest
  revision of a change that is still open or published.
* **State.** Each actor's newest decision counts. A review is `rejected`
  once anyone rejected (final), `changes_requested` while anyone's newest
  decision asks for changes, `approved` once a person approved, and `open`
  otherwise.
* **Person or agent.** Each reviewer and decision is stored with its user's
  own kind, and the database refuses a mismatch. An agent's approval is
  counted apart (`agent_approvals`) and never makes a review `approved`.
* **Who decides.** A requested reviewer or the owner may approve or ask for
  changes. The owner or a person member with write access may reject;
  agents cannot. Nobody may approve a revision whose run they made (the
  run's agent), and only the owner may approve one whose run they started.
* A decision and its event are written in one transaction. Opening the same
  review or asking the same reviewer again changes nothing, and a repeated
  decision request is answered from the request log.

### Review comments

A review takes comments: general ones on the review, and line comments on
a line of the reviewed revision's diff (file, side `old`/`new`, line on
that side: the same three parts as the diff's line anchors). Replies form a
thread one level deep. A review comment is an ordinary comment of the task
(formatting, mentions, edits, deletion) that also names the review; it is
left out of the task's own discussion.

* **Resolving.** A thread is resolved or reopened by a requested reviewer,
  the revision's author (the run's agent or the person who started the
  run), the thread's author or the owner.
* **Notifications.** A new comment or reply notifies, once each, the person
  who started the revision's run, the requested reviewers and the people in
  the thread, through the ordinary notifications; never the writer, never
  an agent (agents are reached by mentions).
* The comment, its mentions, notifications and events are written in one
  transaction; a repeated request is answered from the request log.

## API and MCP calls

Paths are under `/api/v1`; the details are in [api.md](api.md) and
[mcp.md](mcp.md).

| REST | MCP | What it does | Who |
|---|---|---|---|
| `GET /projects/{key}/issues/{number}/change` | `get_change` | The task's change (being worked on, else the newest, else `null`), its revisions, the newest integration attempt and `integration_allowed` | anyone who may read the task; an extension with `issues.read` |
| `GET /projects/{key}/issues/{number}/change/files?revision=` | `get_change_files` | The files a revision changed against its run's base | the same |
| `GET /projects/{key}/issues/{number}/change/diff?from=&to=` | `get_change_diff` | The diff between two revisions, or from `base` | the same |
| `POST /projects/{key}/issues/{number}/change/integrate` (`Idempotency-Key` required) | `integrate_change` (`request_id` required) | Integrate the change into the base branch | a person with a write key, or a coordinator agent of the project; never an extension |
| `GET /projects/{key}/integration` | - | `{"allowed"}`: the project's "allow integration" setting | anyone who may read the project |
| `PUT /projects/{key}/integration` | - | Turn "allow integration" on or off | the owner |
| `GET /projects/{key}/issues/{number}/change/reviews` and `.../reviews/{review}` | `list_reviews`, `get_review` | The reviews of the change, with reviewers and decisions | anyone who may read the task; an extension with `issues.read` |
| `POST /projects/{key}/issues/{number}/change/reviews` | `open_review` | Open the review of the newest revision | a writer; never an extension |
| `POST .../change/reviews/{review}/reviewers` | `request_reviewer` | Ask a person or an agent to review | a writer; never an extension |
| `POST .../change/reviews/{review}/decisions` | `decide_review` | Approve, request changes or reject | see "Reviews" above; never an extension |
| `GET .../change/reviews/{review}/comments` | `list_review_comments` | The review's threads and how many are open | anyone who may read the task; an extension with `issues.read` |
| `POST .../change/reviews/{review}/comments` | `add_review_comment` | A general or line comment, or a reply | a writer; never an extension |
| `PATCH .../comments/{comment}` | `edit_review_comment` | Edit one's own comment | its author or the owner |
| `POST .../comments/{comment}/resolve`, `.../reopen` | `resolve_review_thread` | Resolve or reopen a thread | see "Review comments" above; never an extension |

Pages: the task's Changes tab `/p/{key}/{number}/changes` (its Integrate
button posts to `/p/{key}/{number}/changes/integrate`), and "Allow
integration" under Integration in the project settings.

The Changes tab is also the review surface:

* **Diff.** Each file is a collapsible block with old and new line numbers
  and a file list (beside the diff on a wide screen, above it on a narrow
  one). Every line has a stable anchor: the file's `f-` plus the 64-bit
  FNV-1a hash of its path in hex, then `-L{n}` for a removed line (old
  number) or `-R{n}` for any other (new number), with `data-path`,
  `data-side` (`old`/`new`) and `data-line` on the line. Hunk headers and
  notes have none.
* **Review panel.** It names the revision the review is for, its state,
  the reviewers and the decisions, and says plainly when the newest
  revision has no decision yet. Approve, Request changes and Reject (with
  an optional note) are drawn only for someone the rules above let use
  them. They post to `/p/{key}/{number}/changes/decide` with the page's
  request id and the revision it showed. That opens the review when there
  is none yet and records the decision in one transaction; a newer revision
  than the page showed is refused. Decisions also show in the task's
  activity. The panel also counts the open comment threads.
* **Comments.** The threads of the newest revision's review: general ones
  below the diff with a plain form for a new one, line threads under their
  line, and a list of the line threads linking to them. A line's number is
  a plain link (`?path=&side=&line=`, keeping `from` and `to`) that opens
  the line's comment box under it. New-side lines take comments whenever
  the newest revision is shown; removed lines only in the diff from the
  run's base. A new comment or reply posts to
  `/p/{key}/{number}/changes/comments` with the page's request id and the
  revision it showed (opening the review when there is none yet); edit,
  resolve and reopen post `action` to
  `/p/{key}/{number}/changes/comments/{comment}`. Reply, edit, resolve and
  reopen are drawn only for someone the store's rules let use them; a
  resolved thread is drawn collapsed. A `review_comment` notification in
  the inbox links to the tab's comments.
* **Earlier revisions.** Open threads of earlier revisions' reviews show on
  the newest one; resolved ones stay with their review. A line thread is
  followed through the diff between its revision and the newest (the same
  cached pair diff the tab shows): an unchanged line carries over to its new
  number, in a renamed file too, and is drawn under that line; a changed or
  removed line, a deleted file, a binary or too-large diff, or a removed
  line whose base moved marks it outdated, with the reason and a link to
  the line in the revision it was written on. These threads take resolve
  and reopen but no replies.
* **Since your last review.** When the reader decided on or commented on an
  earlier revision, a link shows the diff from that revision to the newest.
  When the newest revision has no decision, the panel names who decided on
  or was asked to review the earlier one and must review again.

## Events emitted

All of entity `change`, with the project's key, delivered to extensions with
`issues.read` (see "Events in" in [extensions.md](extensions.md)).

| Event | When | Payload |
|---|---|---|
| `change.created` | a run's end starts a new change | `issue_id`, `number`, `provider`, `identifier`, `state` |
| `change.revision_added` | a run's end adds a revision | `issue_id`, `number`, `revision_id`, `revision`, `run_id`, `files_changed` |
| `change.state_changed` | a change moves between states (so far only on integration) | `issue_id`, `number`, `from`, `to` |
| `change.integrated` | an integration attempt joined the change (after `change.state_changed`) | `issue_id`, `number`, `request_id`, `target`, `revision`, `result` |
| `change.conflicted` | an integration attempt found conflicts; nothing changed | `issue_id`, `number`, `request_id`, `target`, `revision`, `files` |

Reviews write `review.opened`, `review.reviewer_requested`,
`review.decision_recorded`, `review.thread_resolved` and
`review.thread_reopened` (entity `review`; payloads in
[extensions.md](extensions.md)).

The setting writes `project.updated` `{allow_integration}` (entity
`project`). A failed attempt writes no event. The actor is the agent's user
for events at a run's end and the person or agent who asked for an
integration.

## Limits

| What | Limit |
|---|---|
| One provider call (the git provider) | 60 s for all the git commands of the call (`git::TIMEOUT`); a worker's clone or fetch has 30 minutes |
| A git command's output | 4 MiB standard output, 16 KiB error output |
| Files listed for a revision | 500 (the count is kept whole) |
| A diff's patch | 2 MiB; one file's part over 256 KiB, a binary file or a file past the cut carries a note instead of text |
| Diffs kept in memory | the newest 64 pairs |
| Conflicting files recorded for an attempt | 500 |
| A failed attempt's message | 1000 characters |
| Reading a moved branch again during integration | 3 times |

## Not supported

* Providers other than git. There is no Perforce (or other) provider yet.
* Hosting repositories. Aurora works in a repository on the server's disk
  (`repo_path`) or, on a worker, in a clone of an address the project names;
  it serves no repository and never pushes (`publish` and `update` answer
  `unsupported`).
* Backfill. Runs that ended before the change tables existed have no change
  and get none.
* Diffs of a worker's revisions: their commits are on the worker, so the diff
  answers `409`.
* Integration into a branch that is checked out in a working tree of the
  server's repository (refused), and integration Aurora starts by itself
  (never; a person or a coordinator asks).

## Writing another provider

A new provider implements `aurora_exec::vcs::Provider`
(`crates/aurora-exec/src/vcs/mod.rs`); each method's documentation says what
it must do, how it is safe to repeat and which `ErrorKind` to answer with.

* Keep everything specific to the tool inside the provider's own module,
  with its platform code in a `platform` module chosen at build time, as
  `crates/aurora-exec/src/git` does.
* Callers store only `RevisionId`s. The provider's name is stored on the
  change (`changes::GIT` is the only one today).
* Every method takes a time limit for the whole call and must leave nothing
  half made when it runs out.
* An operation the tool cannot do answers `ErrorKind::Unsupported` and
  changes nothing.
* Examples to start from: the git provider
  (`crates/aurora-exec/src/git/provider.rs`), the smallest implementation in
  the interface's tests (`Fake` in `crates/aurora-exec/src/vcs/tests.rs`),
  and the test double `Double` in
  `crates/aurora/src/gitwork/integrate/tests.rs`, which drives integration
  end to end without git.
