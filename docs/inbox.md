# Attention inbox

The inbox is one list of every open decision that waits for a person. It is
derived from the state that already records each decision; nothing of an item
is copied, so an item goes away by whatever route resolves its cause and there
is nothing of the inbox's own to clear. The store query is `inbox::items`
(crate `aurora-store`); it is read over `GET /api/v1/inbox` and the MCP tool
`get_inbox` (see below). The only data the inbox stores is
who an item is given to, until which day it is put aside, and a history of
what was done from it (`inbox_triage`, see below).

## The page

`/inbox` has three tabs: Waiting, Put aside and Done. Waiting lists the items
in three cards by what is asked of the person: "Questions for you"
(`needs_person`, `coordinator_question`), "Ready for your decision"
(`confirmation`, `coordinator_proposal`, `review_request`,
`link_confirmation`) and "Stopped" (the rest). Inside a card the order is:

1. the item that holds up the most open cards first: the open cards that wait
   on its card through `blocks` links, directly or through other open cards
   (a finished card ends the chain; an idea holds up none);
2. then the oldest;
3. then by project, card or idea, and number.

This is `inbox::ranked`. Each item links to its card. It shows its most
pressing signal with the buttons that settle it, and its other signals below
with theirs. A filled button settles the item on the page; an outlined one
opens the place where it is settled, or is the second choice. The run, giving
the item to someone, putting it aside and dismissing it are in the item's menu.

With more than one project, a picker leaves the items of one
(`/inbox?project=KEY`).

The sidebar and the phone menu show an Inbox entry with the number of items
waiting in every project (`inbox::count`), on every page. Items put aside are
not counted until their day.

## Acting from the inbox

Each item carries the actions that settle its signals. They are plain forms
posted to `/inbox/act`, and each calls the same store function as the card
page, the idea page or the API, with the same permission checks:

| Kind | Actions | Same change as |
|---|---|---|
| `confirmation` | Confirm, Send back (with a reason) | `confirmation::confirm`, `confirmation::send_back` (the confirmation endpoints) |
| `needs_person` | Answer: a comment on the card, with the asked question quoted above it, and the team once more. A question also offers its ready answers, as buttons or, when several may be picked, as tick boxes sent together with the typed text. Dismiss | `asked::answer_run`, `inbox_triage::dismiss_run` |
| `coordinator_question` | Decide on the card (a link), Dismiss | `inbox_triage::dismiss_run` |
| `coordinator_proposal` | Accept, Refuse | `coordinator_model::decide` (the proposals endpoint) |
| `run_failed` | Try again: a new run of the same team in the same workflow step; refused when the card or the team cannot take one. Dismiss | `run_restart::retry`, `inbox_triage::dismiss_run` (only the inbox offers them; event `run.dismissed`) |
| `check_failed` | See what is missing: a link to the card | |
| `review_request` | Review the change: a link to the card's change page, where the decision is made | `reviews::decide` (the change page's review form) |
| `validation_failed` | See the tests: a link to the card's change page; a later run of the definition on the card must pass | |
| `outside_paths` | Look at the files: a link to the card's change page, where the owner can allow them | `write_limit::override_paths` (the change page) |
| `link_confirmation` | Go on, Stop here | `workflow_engine::confirm`, `workflow_engine::reject` (the card's workflow confirmations) |
| `workflow_limit` | Open the card, Dismiss | `workflow_engine::dismiss` |
| `held` | Open the card, to remove the hold label | |
| `idea_questions` | Answer each open question | the idea page's answer form |
| `idea_breakdown` | Accept, Refuse (with a reason); only for the owner or an approver | `idea_delivery::accept`, `idea_planning::refuse` |

An action is refused with a conflict when the item no longer waits, or no
longer waits for that (a link of another card, a proposal that was replaced);
the page then says so. Every form carries a request id, so a repeated post
applies once. The action, its own event and the inbox's history entry are one
transaction. After the post the page comes back with the same filter and a
notice.

"Run anyway" belongs to a queued run held by another run's areas, which is not
an inbox kind; it stays on the run and card pages.

## Assignment, deferral and history

An item's menu gives it to a person (any enabled person) or to nobody, and puts
it aside until tomorrow, Monday or a later day (`YYYY-MM-DD`, from the start
of that day, UTC) or brings it back now. A put-aside item leaves the list and
the count and is shown on the tab "Put aside" until its day. Both are only labels
on the item: the card or idea, and the agents waiting on it, are not changed.

A choice belongs to the item it was made for: it applies while the item has
been waiting since before the choice was made. When the item is resolved and
the same card or idea later needs a person again, the new item starts
unassigned and not put aside.

The tab "Done" lists the last 20 entries: who did what to
which item, and when, with the reason or answer. It records what was done from
the inbox (actions, assignments, deferrals); a decision taken on the card or
idea page resolves the item without an entry.

The store module is `inbox_triage`: `assign`, `defer`, `record` (an action's
entry, written in the action's transaction), `triaged` (the ranked items with
their choices) and `history`. Each assignment or deferral is one transaction
with its history entry and its event, `inbox.assigned` or `inbox.deferred`
(entity `inbox_item`, payload: subject, number, label, kind and `assignee_id`
or `until`). A choice that changes nothing writes nothing. The tables are
`inbox_triage` (one row per card or idea) and `inbox_history`.

## Reading over the API and MCP

`GET /api/v1/inbox` ([api.md](api.md#get-apiv1inbox)) and the MCP tool
`get_inbox` ([mcp.md](mcp.md#get_inbox)) give the page's items in the same order,
with the filters `project` and `kind`, the waiting items and the put-aside ones
apart, with each item's assignee and deferral, and the caller's count. Agents
and other keys only read: there is no endpoint or tool for the actions,
assignment or deferral, which stay with people on the page. A restricted
agent's key sees only its allowed projects, and asking for another project is
refused.

## Item kinds

| Kind | Open while | Resolved by |
|---|---|---|
| `confirmation` | the card is ready for confirmation | Confirm, Send back, a person moving it to a completed column |
| `needs_person` | a run ended `needs_person` and is still the card's newest run | a person's comment on the card after the run ended, a newer run, Dismiss on its question |
| `needs_person` (uncommitted work) | a successful run left files uncommitted in its working copy and is still the card's newest run; also on a completed card | a person's comment on the card after the run ended, a newer run; archiving or canceling the card |
| `coordinator_question` | the coordinator asked what to do with a stopped card and the run it asked about is still the card's newest | a newer run, a person's comment or a person moving the card to another column after the question, Dismiss. It takes the place of that run's `run_failed` |
| `coordinator_proposal` | a card the coordinator proposed is unanswered, in a backlog column with nobody doing it | Accept, Refuse, giving it a team, moving it out of the backlog |
| `run_failed` | the card's newest run failed, was interrupted or was stopped by a budget | a newer run (also a queued one), a person moving the card to another column after the run ended, Dismiss. A comment does not resolve it, nor does a move by an agent or the server, such as the one that returns an interrupted run's card to the unstarted column |
| `review_request` | the viewer, a person, was asked to review the newest revision of the card's change and has not decided on it | their decision, a newer revision (its review asks again, as one item), the review rejected, the change integrated or abandoned |
| `validation_failed` | a validation run failed on the card's change; also on a completed card | a later run of the same definition on the card passing; archiving or canceling the card |
| `outside_paths` | the newest revision of the card's change has files outside its context's paths; also on a completed card | the owner allowing that revision, the change integrated or abandoned; archiving or canceling the card |
| `link_confirmation` | a workflow link waits for confirmation on the card | Confirm or Reject |
| `workflow_limit` | a "Waiting for a person" marker is open on the card | Dismiss, a person changing or deleting the workflow |
| `held` | the card carries the hold label of an enabled workflow | removing the label, turning the workflow off, unsetting its hold label |
| `idea_questions` | the idea is at `needs_answers` | answering the questions, dropping the idea |
| `idea_breakdown` | the idea is at `breakdown_proposed` | accepting or refusing the breakdown, dropping the idea |

A run whose agent ends with `NOT_FINISHED` is started once more, in every
column that takes a run, with the coordinator on or off; no review is opened
for what it committed. If that second run cannot finish either, or no second
run can be made, the card has one `needs_person` item. A run that asks a
question (`NEEDS_PERSON`) or states no result is not repeated. A queued second
run that is canceled before it starts leaves the first run's item.

Every card source also ends when the card is archived or enters a completed or
canceled column, except those marked "also on a completed card".

`review_request` is personal: only the requested person sees it, in the list
and in the navigation's number. An agent asked to review gets no item. A
`validation_failed` on a card assigned to a person is theirs alone too. Every
other kind is the same for everybody.

## Items

Each item has its kind, project key, subject (card or idea) with its number,
label and page link, title, age, a one-sentence reason and what it blocks.

Several signals about the same card or idea collapse into one item. The item
shows the most pressing one, in the order of the table above, and keeps all of
them in `signals`; its age is that of its oldest signal. Items are listed
oldest first. The query can be limited to a list of project keys.

## Cost

Each source starts from an index on its own state (the partial indexes of the
`inbox` migration, plus the existing ones on run outcomes, workflow markers and
issue labels), so the cost grows with the number of open decisions, not with
the number of cards. A store test checks the query plan for full scans of any
table that grows with the board.

Measured with a debug build on a seeded database in a temporary folder:

| Cards | Open items | Query time |
|---|---|---|
| 20,000 | 1,200 | 12 ms |
| 200,000 | 12,000 | 105 ms |
