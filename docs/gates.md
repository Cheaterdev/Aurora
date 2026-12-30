# Execution gates

Several separate rules decide today whether a run may start or a workflow link
may act. This document lists them all, with the code that applies each one,
and describes the gate interface they will be moved behind, one at a time.

Rules moved so far:

- the area hold (a run that touches the same code as another waits) is the
  gate `areas`, and "Run anyway" lifts it (see [The area hold](#the-area-hold));
- a run of a blocked card waits: the gate `blockers`, also lifted by "Run
  anyway" (see [The blocker hold](#the-blocker-hold));
- where the project asks for it, a run of a card outside the open cycle waits:
  the gate `cycle`, which nobody lifts (see [The cycle
  hold](#the-cycle-hold));
- a paused workflow, round limits and budgets, and creation caps are the gates
  `workflow_pause`, `workflow_limits` and `creation_caps`; the "Waiting for a
  person" marker's Dismiss is the override of a limit (see [Workflow limits,
  budgets and pauses](#workflow-limits-budgets-and-pauses));
- intake readiness and confirmation by a person are the gates
  `intake_readiness` and `confirmation` on moving a card (see [Readiness and
  confirmation](#readiness-and-confirmation)).

Every other rule below still runs where it always has.
The interface and the decision event exist so that each rule can be moved
without changing what it does.

## The operations

| Operation | What happens when it goes ahead |
|---|---|
| `start_run` | A run is created for an agent on a card and starts, or waits in the queue and is promoted later. Triggers: assignment, mention, manual start, an automation's `start_agent`, a workflow's `start_node` or `delegate`. |
| `follow_link` | The workflow engine acts on a due firing of a link: start a node's run, delegate, comment, move, create a card. |
| `move_card` | A card enters a column: a person, an agent or a workflow link moves it, or it is created there. |
| `integrate` | A task's change is joined into the project's base branch (see `docs/version-control.md`). Its subject is the change. The gate `integration_setting` (owner `version_control`, permanent, lifted by nobody) blocks it while the project does not allow integration, which is the default. The gate `review_approval` (owner `review`, permanent, lifted by a person: in practice the owner's override) blocks it while the project requires review and the change's newest revision has no approval (see `docs/review.md`). The gate `validation_required` (owner `validation`, permanent, lifted by a person: in practice the owner's override) blocks it while the project requires validation (off by default) and the newest revision has not passed its required checks (see "Validation on a task" in `docs/api.md`). The gate `path_limit` (owner `review`, permanent, lifted by a person: in practice the owner's override) blocks it while the newest revision changes files outside its context's paths; the same rule refuses an approval of that revision (see "Limiting changes to a context's paths" in `docs/agents.md`). |

Of the rules on moving a card, intake readiness and confirmation are gates of
`move_card`; the completion policy's blockers and check rules are not moved
yet.

## Inventory

Columns: **Rule**: what stops the operation. **Where**: the function that
decides it today. **Owner**: the part of Aurora that owns it. **Lasting**:
whether it clears by itself (temporary) or stays until a person changes
something (permanent). **Lifted by**: who can let the operation go ahead
anyway.

### Starting a run

| Rule | Where | What happens | Owner | Lasting | Lifted by |
|---|---|---|---|---|---|
| Agent disabled, or its user disabled | `runs::create_run_choosing`; re-checked for queued runs in `runs::queued_problem` | Refused (`422`); a queued run is canceled "agent disabled" | agent | permanent | a person enabling the agent |
| Project not in the agent's `projects` | same | Refused; a queued run is canceled | agent | permanent | a person editing the agent |
| Card archived | `runs::queued_problem` | A queued run is canceled "issue archived" | runner | permanent | a person restoring the card |
| Card already has an active run | `runs::create_run_choosing` | Refused (`409`) | runner | temporary (the run ends) | nobody |
| Same trigger event already started this agent | `runs::create_run_choosing` | Answered with the existing run (`duplicate`) | runner | permanent | nobody |
| Context must be chosen on the card | `runs::create_run_choosing` via `project_contexts::resolve` | Refused "choose the context on the issue" | runner | permanent | a person choosing a context |
| Context problem (missing, archived, `single` agent busy elsewhere) | `contexts::choose_context`; `runs::queued_problem` for archived | The run is recorded `failed` with the reason; a queued run is canceled "context archived" | runner | permanent | a person fixing the context |
| Context busy (another run of the same context) | `runs::context_is_busy`, `CONTEXT_FREE` in `runs::next_startable` | Queued "context busy" | runner | temporary | nobody |
| Machine limit `max_runs` | `runs::has_capacity` | Queued | runner | temporary | nobody (an operator can raise the limit) |
| Agent limit `max_concurrent` | `runs::has_capacity`, `runs::next_startable` | Queued | runner | temporary | a person raising the limit |
| Older startable run waits | `runs::has_capacity` | Queued (it goes first) | runner | temporary | nobody |
| Queue full (`max_queued_per_agent`) | `runs::create_run_choosing` | Refused (`409`, "queue full") | runner | temporary | nobody |
| Queue wait exceeded (`max_queue_wait_ms`) | `runs::schedule` | The queued run is canceled | runner | permanent | nobody |
| Area hold: a run that touches the same code goes ahead | gate `areas` (`areas::AreaHold`, over `areas::hold_for` and `areas::queued_hold`), asked through `gates::evaluate` by `runs::create_run_choosing`, `runs::next_startable` and the queue view | Queued with the hold text | areas | temporary (the other run ends) | a person: "Run anyway" (`areas::override_hold`, `run.hold_overridden`) |
| Blocker hold: the card's blockers are not done or not integrated | gate `blockers` (`blocker_hold::BlockerHold`), asked like the area hold | Queued `blocked by KEY-n` | runner | temporary (the blockers finish) | a person: "Run anyway" |
| Cycle hold: the project starts only cards of its open cycle (off by default) | gate `cycle` (`cycles::CycleHold`), asked like the area hold | Queued, saying why the card is outside | cycles | temporary (its cycle is planned or paused) or permanent (the card is in no cycle) | nobody |
| The run's workflow is paused, or the card carries the workflow's `hold_label` | `runs::next_startable`, `runs::held_back` | The queued run stays queued | workflow | temporary | whoever may resume the pause, or edit the card's labels |
| Server stopping | `runs::schedule` (`start` false) | Nothing is promoted | runner | temporary | nobody |
| Agent trigger off (`on_assign`, `on_mention`) or card outside the agent's projects | `agents::triggers_for_event` | No run is created | agent | permanent | a person editing the agent |

Rules that **stop a run that is already going** (they do not stop a start, but
the gate view must explain them):

| Rule | Where | What happens | Owner | Lasting | Lifted by |
|---|---|---|---|---|---|
| Agent budget `max_run_seconds` / `max_cost_micros` | `aurora::runner` (`End::Budget`, `budget_text`) | The run ends `canceled`, `budget_stop` set | agent | permanent for that run | a person raising the budget for later runs |
| Usage-limit hit (provider limit in the last output lines) | `aurora::runner` with `runner::limit`; stored by `runs::finish_run` | The run ends `canceled`, `limit_hit` and `limit_reset_at` set, `run.limit_hit` | agent | temporary (until the reset time) | nobody; later runs are not held back automatically |
| Run time limit `timeout_seconds` | `aurora::runner` | The run ends `failed` | agent | permanent for that run | a person raising the limit |
| A workflow node's rights and scope (calls of a run the node started) | `workflow_limits` (`record_refusal`, `run.access_refused`) | The call is refused | workflow | permanent for that run | a person editing the node |

### Following a workflow link

Checked in `workflow_engine::match_event` (when an event is matched),
`workflow_engine::fire_due` (which firings are due) and `workflow_engine::act`
(the due firing), in this order.

| Rule | Where | What happens | Owner | Lasting | Lifted by |
|---|---|---|---|---|---|
| Workflow paused (by a person, an agent, or automatically) | gate `workflow_pause` (`workflow_engine::WorkflowPause`), asked by `fire_due` and by the batch start | Firings wait | workflow | temporary | a person; an agent with `manage_workflows` only for an agent's pause |
| Automatic pause: burst of people's changes, plan document edited, card in flight taken away | `workflow_auto_pause::check` makes the pause; gate `workflow_pause` holds the firings | The workflow pauses (`workflow.paused`, `automatic`) | workflow | temporary | a person |
| Plan check needed or running (`validating_run`), plan needs re-planning | `fire_due`, `workflow_check::needed`, `act` | Firings wait; a check run starts; `NEEDS_REPLAN` pauses | workflow | temporary | a person accepting or validating the plan |
| Card has an active run (triage, removal review, idea planning links) | `fire_due` | The firing waits | workflow | temporary | nobody |
| Held card (`hold_label`) | `workflow_engine::held`, in `match_event` and `act` | Events match nothing; a due firing ends `skipped_stale` "the card is held" | workflow | temporary | anyone who may edit the card's labels |
| Workflow off or deleted, card gone, archived, moved, reassigned, closed by a person, newer run, event no longer kept, condition no longer holds | `act` | `skipped_stale` with the reason | workflow | permanent for that firing | nobody |
| Definition problem now, node outside scope, missing right, unknown or disabled agent, batching misuse | `act` | `refused` with the reason (one comment per card and reason for board actions) | workflow | permanent | a person editing the workflow or agent |
| Round limit | gate `workflow_limits` (`workflow_engine::WorkflowLimit`, over `limit_reached`), asked by `act` | `stopped_limit`, a "Waiting for a person" marker | workflow | permanent | a person: Dismiss, or raise the limit |
| Budgets per day and per workflow run (runs, cost) | gate `workflow_limits`, as above | `stopped_limit`, a marker | workflow | temporary for per-day budgets (the day passes); permanent for per-run budgets | a person: Dismiss, or raise the budget |
| Creation caps (`cards_per_run`, `cards_per_day`) | gate `creation_caps` (`workflow_engine::CreationCap`, over `cap_reached`), asked by `board_action` for `create_card` | `refused`, one comment per card and reason; no marker | workflow | temporary for per-day caps; permanent per run | a person raising the cap |
| Link `requires_confirmation` | `act` (`No::Ask`) | `waiting`; a notification | workflow | permanent until answered | a person: Confirm or Reject |
| Move refused by confirmation or completion policy | `workflow_engine::board_action` via `completion::plan_move` | `refused`; the card is marked ready for confirmation | completion | permanent until a person confirms | a person |
| Then everything under "Starting a run" | `starter.start_node` → `runs::create_run_choosing` | `refused` with the run's reason | as above | as above | as above |

### Moving a card (guarded by the same parts)

| Rule | Where | What happens | Owner | Lasting | Lifted by |
|---|---|---|---|---|---|
| Intake readiness checks failing on entry to a working column, or an untriaged card leaving the wanted column | gate `intake_readiness` (`intake::IntakeReadiness`, over `intake::judge`); `intake::judge` is called from `issues::create_issue`, `issues::move_issue`, `completion::settle_move` | Refused, `issue.readiness_refused` | intake | permanent until the card passes | a person with a `skip_reason` (`issue.readiness_skipped`); never an agent |
| Completion policy: blockers not done | `completion::plan_move`, `completion::guard_move`, `completion::guard_create` | Refused for agents, `issue.completion_refused` | completion | temporary (blockers finish) | a person (the move says `policy.bypassed`) |
| Completion policy: check command | `completion::plan_move`, `completion::settle_move` | Refused for agents unless the check passes | completion | permanent until a passing check | a person |
| A workflow's `refuse_move` block holds for the move (see `docs/workflows.md`) | gate `workflow_move_rule` (`move_rules::MoveRule`), asked through `completion::plan` and, for a new card, `move_rules::refusing` from `issues::create_issue` | Refused for people and agents, `issue.move_refused` | workflow | permanent | nobody; the owner changes or turns off the workflow |
| Human confirmation required | gate `confirmation` (`confirmation::NeedsPerson`, over `confirmation::awaits_person`), asked by `completion` through `confirmation::stops_move` | An agent's move is refused and the card becomes ready for confirmation | completion | permanent until confirmed | a person only |

### Other refusals that are not about work going ahead

Automation loop protection (`automations`: depth and per-minute limits) and
rate limits on the API refuse an action, but they protect the server rather
than decide whether a card's work may proceed. They are not planned as gates.

## The gate interface

The interface lives in `crates/aurora-store/src/gates.rs`.

- **Input:** an operation (`start_run`, `follow_link`, `move_card`,
  `integrate`) and a subject: a card, a run, a workflow firing, a move (a
  card, the column it leaves, the column it enters and who moves it), or a
  task's change, each with its project.
- **Output:** *allow*, or *block* with:
  - `reason`: one plain sentence for the person looking at the card or run;
  - `owner`: `runner`, `areas`, `workflow`, `intake`, `completion`, `agent`,
    `version_control` or `cycles`;
  - `lasting`: `temporary` (clears by itself) or `permanent`;
  - `lift`: `nobody`, `person`, or a person or an agent holding a named right.
- A gate implements the `Gate` trait (`name`, `guards`, `check`). It only
  reads. Gates are listed in the static `REGISTRY`; adding a gate is writing
  the type and adding one line there. There is no loading of gates at run
  time.
- `gates::evaluate` asks every registered gate that guards the operation and
  keeps every block, in registration order.

## The decision event

`gates::record` writes a `gate.decided` event on the subject (`issue`, `run`,
`workflow_firing` or `change`), in the caller's transaction, so a decision commits with
the change it belongs to or not at all:

```json
{"operation":"start_run","outcome":"blocked",
 "blocks":[{"gate":"areas","reason":"DEMO-4 is held by DEMO-2, which changes the same code",
            "owner":"areas","lasting":"temporary","lift":{"by":"person"}}],
 "cause_event_id":812}
```

Recording is safe to repeat. An event is written only when the decision
differs from the last one recorded for the same subject and operation (outcome
and blocks); an *allow* is written only when it lifts an earlier block. A
repeated delivery of the same event, or a re-evaluation that finds nothing new,
writes nothing. `cause_event_id` is the event that led to the evaluation,
when there is one.

Extensions and webhooks can subscribe to it: see [Gate events for
extensions](#gate-events-for-extensions).

## The area hold

The gate `areas` guards `start_run`. It blocks when the card declares areas
that overlap an active run of another card in the same repository; for a run
already queued only the runs that go ahead of it count, and a run a person
released is never held. Its block says:

- `reason`: the hold text the queue shows, "touches the same code as DEMO-1",
  with the warning about names that no context with paths has, when there are any;
- `owner`: `areas`; `lasting`: `temporary` (it clears when the other run
  ends); `lift`: `person`, which is "Run anyway" (`POST /api/v1/runs/{id}/override-hold`
  in the API, `areas::override_hold` in the store).

The gate applies only where the caller runs a queue, as before. A held run
still waits with `waiting_on` `area` and the same reason, and the API answers
did not change. What is new is the record:

- a run created held gets a `blocked` decision, with the run's trigger event
  as cause;
- every scheduler pass records, for each queued run, a hold that started or
  ended since the last pass (an unchanged one writes nothing), so the lift
  when the other run ends is an `allowed` decision with no actor;
- "Run anyway" records an `allowed` decision by the person, whose
  `cause_event_id` is the `run.hold_overridden` event.

## The blocker hold

The gate `blockers` guards `start_run`. A run of a card with a `blocks` link
from an unfinished card is created `queued` and the scheduler starts it once
the last blocker is done. A card also waits for what the cards above it wait
for, except a blocker that is inside that branch. Its block says:

- `reason`: `blocked by DEMO-1, DEMO-2`; a blocker that is in a completed
  column but whose work is not in the base branch is marked `(change not
  integrated yet)`, a canceled one `(canceled)`;
- `owner`: `runner`; `lasting`: `temporary`; `lift`: `person`, which is "Run
  anyway".

A blocker is done when it is in a completed column or archived. A canceled
blocker keeps holding, as for the completion policy: restore it, remove the
link or use "Run anyway". Where the project allows integration, a completed
blocker also holds while it has an `open` or `published` change, or a run with
a branch is still going on it, so that the waiting run starts from a base
branch that has the work.

Not held:

- a run started by a mention or a review request, which answers a question;
- a restart of an interrupted or limited run, which goes on with work that
  already began;
- a workflow's plan check (the workflow's other steps wait for it) and the
  runs of nodes with the `triage`, `removal_review` or `plan_ideas` right.
  These may show `queued` until the next scheduler pass.

Nothing about the wait is stored: the scheduler asks on every pass, so it
survives a restart. Waiting runs do not count towards
`max_queued_per_agent`, hold back no other run for touching the same code, and
the time spent blocked does not count towards the longest queue wait. An agent
is started on a blocked card only where it would have been started anyway, so
an agent with `on_assign` off gets no run.

A card that has a waiting run has an active run: canceling it is the way to
start another. "Run anyway" releases the run from this hold and from the area
hold, now and later.

## The cycle hold

The gate `cycle` guards `start_run` in a project whose owner turned on "Agents
work only on the open cycle" (`PUT /api/v1/projects/{key}/cycle-requirement`;
off by default). A run of a card that is not in the open cycle is created
`queued` and the scheduler starts it once the card is in it. Its block says:

- `reason`: `the card is in no cycle; only cards of the open cycle start`, or
  `the card's cycle "First" is planned` (or `paused`) with the same ending;
- `owner`: `cycles`; `lasting`: `temporary` for a card of a planned or paused
  cycle, else `permanent`; `lift`: `nobody`.

No run is exempt: mentions, restarts and workflow runs wait too. "Run anyway"
does not lift it; the card joins the open cycle, or the owner changes the cycle
or the setting. Pausing or closing a cycle leaves runs that already started
alone and stops new starts.

As for the blocker hold, nothing about the wait is stored, so it survives a
restart, and waiting runs do not count towards `max_queued_per_agent`, hold back
no other run for touching the same code and do not use up the longest queue
wait.

## Workflow limits, budgets and pauses

Three gates guard `follow_link`; their subject is the workflow firing. They
answer *allow* for any other subject and do not guard `start_run`.

| Gate | Blocks when | `reason` | `lasting` | `lift` |
|---|---|---|---|---|
| `workflow_pause` | the firing's workflow is paused, by anyone | `workflow "build" is paused: <pause reason>` (an automatic pause's reason starts `automatic:`) | `temporary` | `person`; for a pause an agent made, a person or an agent with `manage_workflows` |
| `workflow_limits` | following the link now would pass its round limit or one of the workflow's budgets | the words of the firing's reason, e.g. `round limit of link "again" reached (2)`, `budget max_runs_per_day reached (5)` | `temporary` for per-day budgets, `permanent` for round limits and per-run budgets | `person` |
| `creation_caps` | a `create_card` link would pass `cards_per_run` or `cards_per_day` | `creation cap cards_per_day reached (50)` | `temporary` per day, `permanent` per run | `person` |

The owner of each is `workflow`.

The engine asks each gate on its own, with `gates::evaluate_with`, at the
point where it always checked the rule: the pause when it picks the next due
firing or batch, the limits after the scope, rights and agent checks and
before confirmation, the caps when it is about to create the card. The order of
the checks, the firing states, the reasons, the comments and the markers are
unchanged. The three are also in the registry, so `gates::evaluate` on a firing
reports every one that stops it.

Budgets and caps count over the last day. The engine asks them at its own
time (`WorkflowLimit::at(now)`, `CreationCap::at(now)`); the registered ones
(`::NOW`) count up to the present moment.

What is recorded:

- a firing stopped by a limit or refused by a cap gets a `blocked` decision on
  the firing, with the firing's newest event as cause, written with the
  firing's own state;
- **Dismiss** on the "Waiting for a person" marker is the override of a limit.
  The marker and Dismiss work as before (only a person, once, the firing stays
  `stopped_limit`); it also records an `allowed` decision by the person, whose
  `cause_event_id` is the `workflow.dismissed` event. A cap refusal has no
  marker: a person lifts it by raising the cap;
- a pause records nothing on the firings it holds: the pause and the resume
  are already `workflow.paused` and `workflow.resumed` events, and the held
  firings act or are decided once it ends.

Not moved: a queued run of a paused workflow, or on a card carrying the
workflow's `hold_label`, still waits through `runs::held_back` and
`runs::next_startable`.

## Readiness and confirmation

Two gates guard `move_card`; their subject is the move. They answer *allow*
for any other subject and guard no other operation.

| Gate | Blocks when | `reason` | `owner` | `lasting` | `lift` |
|---|---|---|---|---|---|
| `intake_readiness` | the project's intake gate is on and the card enters a working column without passing its readiness checks, or it leaves the wanted column and the mover is not the triage agent (for a person: only into the working list) | the refusal text, e.g. `readiness gate: DEMO-4 cannot move to Todo: failing checks: goal (...). Only a person may skip the gate.` | `intake` | `permanent` (until the card passes) | `person`: a move with a `skip_reason`; never an agent |
| `confirmation` | an agent moves a card that needs a person's confirmation into a completed column from outside one | `completion refused: only a person can confirm this card; it is now ready for confirmation` | `completion` | `permanent` (until confirmed) | `person`: Confirm, or moving the card by hand |

The words are the ones the refused move answers with; they depend on the
mover, which is why the mover is part of the subject.

The completion policy asks `confirmation` with `gates::evaluate_with` at the
three points where it always checked the rule: when it plans an agent's move,
after a passing check in `issues::move_issue_with`, and in
`completion::settle_move`. The order of the rules (blockers, then the check,
then confirmation), the refusals, comments and events are unchanged.

Moves still call `intake::judge` itself, because a move records more than a
yes or no: the checks a card passed (`issue.readiness_passed`) and a person's
skip with its reason (`issue.readiness_skipped`). The gate is the same
function without a skip reason, so it blocks exactly when such a move would
be refused.

Neither gate writes `gate.decided` events. The refusals are already recorded
as `issue.readiness_refused` and `issue.ready_for_confirmation`, and a decision
on a move would be an event on the card, which workflows, automations and
webhooks see; adding one would change what they do.

## Why is this blocked

The card page and the run page have one place that lists every block the
gates hold now: a "Why this is blocked" note under the head, shown only when
something is blocked. Each line says what is stopped, the plain reason, the
part that owns the rule, whether it clears by itself, and who may lift it.
It is server-rendered and works without script. The same data is
`GET /api/v1/projects/{key}/issues/{number}/blocks` and
`GET /api/v1/runs/{id}/blocks` in the API (see `docs/api.md`) and the
read-only MCP tool `get_blocks` (see `docs/mcp.md`).

The list is asked live with `gates::evaluate` (`why_blocked::for_issue` and
`why_blocked::for_run` in the store), so it is what the operation itself would
be told now; it writes nothing. On a card it asks about:

- starting each queued run of the card (`start_run`);
- each workflow firing of the card that is pending, or stopped at a limit
  whose marker is still open (`follow_link`);
- when an agent is assigned, that agent moving the card into each other
  column (`move_card`). Moves are not recorded, so this is the only way to see
  what would stop them. A person's moves are not asked about: a person who
  moves the card is told the reason at once.
- integrating the card's change (`integrate`), once an attempt was blocked
  (its last recorded decision is a block); before anyone tries, nothing is
  listed, so a project that never integrates shows nothing.

On a run it asks about starting it while it is queued; a run that started has
nothing listed. Rules that are not gates yet (see the inventory) are not in
the list.

## Overrides

An override lets an operation go ahead although a gate blocks it. Who may
override a gate is the `lift` of its block, and the same check
(`gates::may_lift`) applies everywhere:

| `lift` | Who may |
|---|---|
| `nobody` | nobody; the cause itself must change |
| `person` | any signed-in person; never an agent |
| `person_or_agent_with` a right | a person, or an agent whose settings hold that right (`manage_workflows`, `manage_automations`, `manage_contexts`) |

The overrides there are:

| Gate | Override | Who | Reason recorded |
|---|---|---|---|
| `areas`, `blockers` | "Run anyway" on the run (`POST /api/v1/runs/{id}/override-hold`); each gate that blocks gets its own record | a person | `Run anyway` |
| `workflow_limits` | Dismiss on the "Waiting for a person" marker | a person | `Dismiss: the card goes on without the workflow` |
| `intake_readiness` | a move with a `skip_reason` | a person | the skip reason |

`workflow_pause` is lifted by resuming the workflow, `confirmation` by a
person confirming, and `creation_caps` by raising the cap; those change the
cause, so they are not overrides. A block whose `lift` is `nobody` has none.

Every override goes through `gates::record_override`, which refuses anyone
the block's `lift` does not allow (`403`) and writes a `gate.overridden` event
**on the card**, in the same transaction as the act, so it is in the card's
activity with the person and the reason ("lifted the areas gate", "Reason:
Run anyway"):

```json
{"operation":"start_run","gate":"areas","about":{"kind":"run","id":12},
 "reason":"Run anyway","lift":{"by":"person"},"cause_event_id":815}
```

`about` is the subject the block was on (`run`, `workflow_firing` or
`issue`); `cause_event_id` is the act's own event (`run.hold_overridden`,
`workflow.dismissed`, `issue.readiness_skipped`), which is written as before.
For `areas` and `workflow_limits` the act also records the `allowed` decision
described above. An act that changes nothing (a second "Run anyway") writes
no override.

## Re-evaluation

A recorded block may lift (or begin) because of something that happens
elsewhere: the other run ends, a person raises a limit. The consumer
`gate-recheck` (`gate_recheck` in the store, a background task of the server)
reads the event log and, for each event whose kind a registered gate lists in
`Gate::rechecked_on`, asks every gate again about the open subjects of the
operations that gate guards and records each decision with `gates::record`,
with that event as `cause_event_id` and no actor:

| Gate | Re-checked on | Subjects asked again |
|---|---|---|
| `areas` | `run.finished`, `issue.areas_changed`, `project_context.created`, `project_context.updated` | every queued run (`start_run`) |
| `blockers` | `issue.moved`, `issue.archived`, `link.removed`, `change.state_changed`, `run.finished`, `project.updated` | every queued run (`start_run`) |
| `cycle` | `cycle.state_changed`, `issue.updated`, `project.updated` | every queued run (`start_run`) |
| `workflow_limits`, `creation_caps` | `workflow.updated` | every firing of the event's project whose last recorded decision is a block (`follow_link`) |

Moves are never recorded, so nothing of theirs is asked again; the pause
records nothing on its firings either.

Re-evaluation only records. A queued run is still started by the scheduler,
which keeps recording the holds it sees on each pass; whichever of the two
notices a change first writes it, and the other finds nothing new. A firing
that stopped at a limit stays stopped: raising the limit records the
`allowed` decision on it, and the next matching event on the card follows the
link again.

The decisions and the cursor move are one transaction. Because recording is
safe to repeat, an event delivered again (after a crash before the commit, or
a cursor moved back) writes nothing new. The failpoint
`gate_recheck_mid_step` kills the process after the decisions are written and
before the commit; the test that uses it checks that nothing of the killed
pass is kept and that, after the restart, each decision is written once.

## Writing a gate

A later module adds a rule by writing a gate in its own file and registering
it; nothing else in the core changes. As a worked example, a gate that keeps
an agent from starting a run while the agent's usage limit has not reset
(today `limit_hit` and `limit_reset_at` are only stored on the run, see the
inventory):

```rust
use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;
use crate::gates::{Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};

pub const USAGE_LIMIT_GATE: &str = "usage_limit";

pub struct UsageLimit;

impl Gate for UsageLimit {
    fn name(&self) -> &'static str {
        USAGE_LIMIT_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::StartRun
    }

    fn check(&self, conn: &Connection, _: Operation, subject: &Subject)
        -> Result<Verdict, StoreError> {
        let Subject::Run { run_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        // The newest reset time of a limit the run's agent hit, if still ahead.
        let reset: Option<i64> = conn
            .query_row(
                "SELECT MAX(o.limit_reset_at) FROM run r JOIN run o ON o.agent_id = r.agent_id
                 WHERE r.id = ?1 AND o.limit_hit <> 0",
                [run_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(match reset.filter(|at| *at > crate::now_millis()) {
            None => Verdict::Allow,
            Some(at) => Verdict::Block(Block {
                reason: format!("the agent hit its usage limit; it resets at {at}"),
                owner: Owner::Agent,
                lasting: Lasting::Temporary,
                lift: Lift::Person,
            }),
        })
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &["run.limit_hit", "agent.updated"]
    }
}
```

Then:

1. Add `&crate::usage_limit::UsageLimit` to `gates::REGISTRY`. The order of
   the list is the order its blocks are reported in.
2. Every place that already asks `gates::evaluate` for the operation now asks
   the new gate too: for `start_run`, run creation, the scheduler and the
   queue view. Remove the rule's old direct check at the same time, so it is
   decided in one place.
3. The "why is this blocked" view, the API and MCP list its block with no
   further work; its decisions are recorded where the operation records
   them, and re-checked after the events in `rechecked_on`.
4. If a person can let the operation go ahead anyway, the act calls
   `gates::record_override` with the gate's name, its `lift` and the reason,
   then records the new decision with `gates::record`.
5. A gate only reads. Its reason is one plain sentence; its `owner`,
   `lasting` and `lift` say where to look, whether it clears by itself and who
   may lift it.
6. Test it like the others: the block's words and kind, a decision written
   once however often it is asked, and the override's rights.

## Gate events for extensions

Both gate events are in the extension catalogue and can be sent by webhooks.
They need `events.read` and `issues.read` (they are about a card's work);
subscribe to `gate.decided`, `gate.overridden` or the family `gate.*`.

| Kind | Subject | Actor | Payload |
|---|---|---|---|
| `gate.decided` | the run, workflow firing or card the decision is about (`run`, `workflow_firing`, `issue`) | the person whose act caused it, or `null` (the scheduler, the engine, the re-check) | `operation`, `outcome` (`blocked` or `allowed`), `blocks` (each `gate`, `reason`, `owner`, `lasting`, `lift`), `cause_event_id` |
| `gate.overridden` | the card | the person (or agent with the right) | `operation`, `gate`, `about` `{kind, id}`, `reason`, `lift`, `cause_event_id` |

A consumer must tolerate repeats like any other: a decision is written only
when it changes, but the same event may be delivered more than once.
