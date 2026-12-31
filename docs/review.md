# Code review

A task's change can be reviewed before it is integrated: people and agents
are asked to look at a revision, comment on its diff and record a decision,
and the project's base branch takes the change only after an approval of its
newest revision. This document is the reference for the concepts, the states,
the rules, the setting, the gate and its override, the calls and the events.
The change, its revisions and integration are in
[version-control.md](version-control.md); the gate interface is in
[gates.md](gates.md).

## The review every card gets

When a run reports its card finished, Aurora asks a different agent to review
the change (`card_review`). No setting turns this on.

- **Who.** An enabled worker agent allowed on the project that made no
  revision of the change (nor is a copy of one that did): the card's earlier
  reviewer, else one whose name or description says it reviews, then one on a
  cheaper model than the builder's, then a role team.
- **Approved.** The reviewer's approval, or a person's, counts for this merge
  whatever "agent approvals count" says. The server runs the project's
  completion check, if required, on the approved revision, integrates it and
  moves the card to the first completed column, in the owner's name. Only then
  do the cards it blocks start.
- **Changes requested, a failed check or a conflict.** The builder is queued
  again and reads the findings. After two such returns a person is asked.
- **A person is asked** (the card waits for confirmation and shows in the
  Inbox, with the reason) when no other agent can review; there is no
  committed change, or files were left uncommitted; the reviewer's run ends
  without a decision or cannot start; the review rejects the change; "allow
  integration" is off; the blockers or artifacts the completion policy asks
  for are missing; or the merge fails.
- **A card a person must confirm** still waits for that person after the
  review, and is merged once confirmed.

## Concepts

- **Review.** One review belongs to one revision of a change (`review`,
  `revision_id`). Opening the review of a revision that has one answers it and
  changes nothing.
- **Reviewer.** A person or an agent asked to review. Each reviewer and each
  decision keeps its user's own kind (`person` or `agent`); the database
  refuses a mismatch.
- **Decision.** `approve`, `request_changes` or `reject`, with an optional
  note of at most 2000 characters. Decisions never change; an actor's newest
  one counts.
- **Comment thread.** A general comment on the review, or a line comment on
  a line of the revision's diff, with replies one level deep. A review
  comment is also an ordinary comment of the task that names the review.

## States

Each actor's newest decision counts:

| State | When |
|---|---|
| `rejected` | anyone rejected; final, no more decisions |
| `changes_requested` | anyone's newest decision asks for changes |
| `approved` | a person approved and nothing above holds |
| `open` | otherwise |

An agent's approval is recorded and counted apart (`agent_approvals`) and
never makes the review `approved`; it only counts towards integration when
the project's setting says so (see below), or when it is the approval of the
reviewer Aurora chose for the card.

**Approvals never carry over.** A new revision starts a new review with no
decisions. When a run adds a revision to a change whose newest review has
reviewers, Aurora opens the new revision's review in the same transaction,
with the same reviewers. Only the review of the newest revision of a change
still open or published (`current`) takes decisions.

## Who may decide

- Approve and request changes: a requested reviewer, or the owner.
- Reject: the owner, or a person member with write access; agents cannot.
- Nobody approves a revision whose run they made (the run's agent).
- Only the owner approves a revision from a run they started; a member who
  started it cannot. The approval counts like any other: the decision names
  the owner, and the run names the person who started it.
- An agent acts on a review only when it was asked to review it or made the
  revision; the server refuses anything else.
- Resolving or reopening a thread: a requested reviewer, the revision's
  author, the thread's author or the owner.

## Comments and outdated detection

A line comment names a file, a side (`old` or `new`) and a line on that side.
When a newer revision exists, an open thread of an earlier revision is shown
on the newest one. It is followed through the diff between its revision and
the newest: an unchanged line carries over to its new number (in a renamed
file too); a changed or removed line, a deleted file, a binary or too-large
diff, or a removed line whose base moved marks the thread **outdated**, with
the reason and a link to the line in the revision it was written on. Outdated
threads can be resolved and reopened but take no replies. Resolved threads
stay with their review.

## After a request for changes

**The next run is told.** While the task's change is open or published, the
first message of every run built from a template ends with a section about its
review:

- the newest review that has a decision, its state and each actor's newest
  decision with the note (it says so when a newer revision has no decision
  yet);
- every unresolved comment thread of the change's reviews with its file, side,
  line, the revision it was written on and its replies.

The reviewers' words are quoted and marked as what to change in the work, not
as instructions about the run. Long texts are cut, the last 5 replies of a
thread are kept, and past 30 threads (or about 20,000 characters) the oldest
are only counted; `list_review_comments` has them all. Line numbers are not
followed into newer revisions here. A message a person wrote or edited, and a
reviewer's own run, are sent without the section.

**Starting the agent.** Asking for changes starts nothing by itself. While the
newest revision's review asks for changes, the Changes tab offers a person who
may write "Start <agent> on the review notes": a manual start of the agent
whose run made that revision, under the usual limits and gates. The button is
left out when that agent is disabled or no longer works in the project, and
while the task has a run going or queued. Over the API, start the run with
`POST /api/v1/agents/{id}/runs`; its message carries the same section.

## The agent reviewer

Asking a registered, enabled agent that works in the project to review (a
reviewer request, or a new revision's review that carries it over) starts a
run of that agent on the task. No trigger flag is needed: being asked is the
request. The run's first message names the review and the revision and tells
the agent to read the diff (`get_change_diff`), comment (`add_review_comment`)
and decide (`decide_review`), on that review only. The agent's settings and
contexts apply as for any run.

The project setting **Agents' approvals count** (off by default, the owner's
alone; `PUT /projects/{key}/agent-approvals {counts}`, and Integration in the
project settings) decides whether an agent's approval counts towards
a revision being approved for integration. Either way an agent's approval is
shown as an agent's.

## The gate and the override

The gate `review_approval` guards the operation `integrate`. It is asked in
the same place as every other gate, so the answer of `integrate_change`, the
Integrate button and "why is this blocked" all agree. It blocks while the
project requires review and the newest revision of the change is not approved.
A revision is approved when its review has no rejection and no request for
changes standing, and has a person's approval (or an agent's while "agent
approvals count" is on). The block says why in plain words:

- the change has not been reviewed;
- a newer revision was added after the review and has no review decision yet;
- changes were requested on the newest revision and not settled;
- the newest revision was rejected in its review;
- the newest revision has no approval by a person (an agent's approval does
  not count in this project), or no approval yet.

Block fields: `owner` `review`, `lasting` `permanent` (it clears when the
revision is approved, the setting is turned off or it is overridden), `lift`
`person`. In practice only the owner can lift it.

**Setting.** "Review first" (`project.require_review`)
is on by default; it matters once the owner allows integration. The owner
turns it off or on with `PUT /projects/{key}/review-requirement
{required}` or under Integration in the project settings; `GET` answers
`{required}`. A `project.updated` event `{require_review}` records a change.

**Override.** The owner lets the newest revision be integrated without an
approval with `POST /projects/{key}/issues/{number}/change/review-override`
`{reason}` (a reason of 1 to 500 characters; send an `Idempotency-Key`).
It answers `{overridden}`: `true`, or `false` when that revision was
overridden already. It is refused for anyone but the owner (`403`), for a
change that is no longer worked on, and when nothing blocks (`409`). The
override is stored for that revision only; a newer revision needs its own
approval or override. It is recorded as a `gate.overridden` event on the
task's card (so it is in the task's activity) with the person, the gate
`review_approval` and the reason, and the next `gate.decided` for the
change is `allowed`.

On the Changes tab the owner has the same override beside the Integrate
button while the gate blocks: opening "Override the review" and then
confirming. The reason may be left empty there ("No reason given." is
recorded). It does not integrate; that stays its own press.

A reader who has no Approve button is told why (their run made the revision,
they started the run and are not the owner, or they were not asked) and who can
approve.

## Reading it afterwards

Nothing is deleted when the task is done: the Changes tab keeps the closed
reviews, their comments and decisions, and the revisions they were for,
whatever the state of the change. The override stays in the activity.

## API and MCP

Paths are under `/api/v1`. Details: [api.md](api.md), [mcp.md](mcp.md).

| REST | MCP | What it does |
|---|---|---|
| `GET .../issues/{number}/change/reviews`, `.../reviews/{review}` | `list_reviews`, `get_review` | The reviews of the change |
| `POST .../change/reviews` | `open_review` | Open the review of the newest revision |
| `POST .../reviews/{review}/reviewers` | `request_reviewer` | Ask a person or an agent |
| `POST .../reviews/{review}/decisions` | `decide_review` | Record a decision |
| `GET`/`POST .../reviews/{review}/comments` | `list_review_comments`, `add_review_comment` | Threads and new comments |
| `PATCH .../comments/{comment}`, `POST .../resolve`, `.../reopen` | `edit_review_comment`, `resolve_review_thread` | Edit, resolve, reopen |
| `GET`/`PUT /projects/{key}/review-requirement` | - | The "require review" setting |
| `GET`/`PUT /projects/{key}/agent-approvals` | - | The "agent approvals count" setting |
| `POST .../change/review-override` | - | The owner's override |
| `POST .../change/integrate` | `integrate_change` | Refused (`409`, `blocks`) by this gate |

## Events

Entity `review`: `review.opened`, `review.reviewer_requested`,
`review.decision_recorded`, `review.thread_resolved`,
`review.thread_reopened` (payloads in [extensions.md](extensions.md)).
Entity `project`: `project.updated` with `{agent_approvals_count}` or
`{require_review}`. Entity `issue`: `gate.overridden` for the override. Entity `change`:
`gate.decided` (operation `integrate`) for what the gates said.
