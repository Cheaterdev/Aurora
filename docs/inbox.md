# Attention inbox

The inbox is one list of every open decision that waits for a person. It is
derived from the state that already records each decision; nothing is copied
or stored, so an item goes away by whatever route resolves its cause and there
is nothing of the inbox's own to clear. The store query is `inbox::items`
(crate `aurora-store`); the API comes later.

## The page

`/inbox` lists the items grouped by project (in key order), then by kind (in
the order of the table below). Within a group the order is:

1. the item that holds up the most open cards first: the open cards that wait
   on its card through `blocks` links, directly or through other open cards
   (a finished card ends the chain; an idea holds up none);
2. then the oldest;
3. then by project, card or idea, and number.

This is `inbox::ranked`. Each item links to its card or idea; an item with a
run, or with several signals, lists each signal with a link to its evidence
(the run, else the card or idea).

The filters (project, kind) are a plain `GET` form, so they work without the
script. A kind filter matches an item that has that signal among any of its
signals, and lists it under that kind.

The sidebar and the phone menu show an Inbox entry with the number of items
waiting in every project (`inbox::count`), on every page.

## Item kinds

| Kind | Open while | Resolved by |
|---|---|---|
| `confirmation` | the card is ready for confirmation | Confirm, Send back, a person moving it to a completed column |
| `needs_person` | a run ended `needs_person` and is still the card's newest run | a person's comment on the card after the run ended, a newer run |
| `link_confirmation` | a workflow link waits for confirmation on the card | Confirm or Reject |
| `workflow_limit` | a "Waiting for a person" marker is open on the card | Dismiss, a person changing or deleting the workflow |
| `held` | the card carries the hold label of an enabled workflow | removing the label, turning the workflow off, unsetting its hold label |
| `idea_questions` | the idea is at `needs_answers` | answering the questions, dropping the idea |
| `idea_breakdown` | the idea is at `breakdown_proposed` | accepting or refusing the breakdown, dropping the idea |

Every card kind also ends when the card is archived or enters a completed or
canceled column.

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
