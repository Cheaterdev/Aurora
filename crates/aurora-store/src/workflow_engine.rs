//! Runs the links of enabled agent workflows (see [`crate::workflows`]).
//!
//! One consumer, [`CONSUMER`], reads the event log. An event that matches a
//! link does not act at once: it becomes a pending **firing** that is due after
//! the link's settle time, and further events for the same link and card join
//! it. The firing, the (link, event) pairs and the cursor move are one
//! transaction. Once the engine has caught up with the log (a workflow which
//! acts as a rule does not wait for that), a due firing looks
//! at the board **as it is then** and either acts or records why not; the run it
//! starts, the run's workflow markers and the firing's new state are again one
//! transaction. Events are hints, not commands.
//!
//! `start_node` starts a run. The other actions change the board as the agent
//! of the link's node (`to`, else `from`), so the rules for agents apply to
//! them; an action block, which has neither, acts as the automation user. A
//! start for a batching node waits for its batch: see `batch`.
//!
//! A block that starts the card's team ([`CARD_TEAM`]) takes the team which has
//! the card when it acts. While the card has none and stays where the event left
//! it, the firing stays pending; [`upcoming`] says so.
//!
//! Blocks that follow a block without a wait or a confirmation are applied by
//! its firing, all or none. The first one that waits or asks gets a firing of
//! its own, recorded in the same transaction, which takes the rest with it.
//!
//! # Confirmation
//!
//! A due firing of a link that needs confirmation becomes `waiting` instead of
//! acting, and owners and members are notified. [`confirm`] only makes it
//! pending again: the engine then looks at the board as for any due firing, so
//! the decision and the action are two transactions and neither can happen
//! twice. [`reject`] ends it.
//!
//! # Limits
//!
//! A firing carries its [`Origin`]: the links followed to cause its newest
//! event. A due firing that would pass a round limit or a budget ends as
//! `stopped_limit`, and the card gets one comment per limit. Only that path
//! stops. A refused board action also gets one comment per card and reason.
//! A stop also leaves a **marker** on the card and notifies owners and members,
//! until a person changes the workflow or [`dismiss`]es it.
//!
//! The events a firing writes are recorded in `workflow_firing_event` under
//! workflow 0 and the empty link key (neither can be a real one), which is how
//! a later event is traced back to it. What comes out of the firing's work
//! afterwards (written with the key of one of its runs, or by an automation
//! answering it) is recorded there too, under the link key `>`: see [`follow`].

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::automations;
use crate::comments::{self, NewComment};
use crate::completion::{self, Plan, Refusal};
use crate::events::{self, Event, EventFilter, Start};
use crate::gates::{self, Decision, Lasting, Operation, Subject};
use crate::idea_planner;
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::projects::{Rejection, UnderLimits, emit_as};
use crate::runs;
use crate::test_definitions;
use crate::validation_runs;
use crate::validation_triggers;
use crate::workflow_auto_pause;
use crate::workflow_check;
use crate::workflow_limits;
use crate::workflow_plan;
use crate::workflows::{self, Branch, CARD_TEAM, Link, LinkAction, Node, Workflow};

mod batch;
mod dry_run;
mod gate;

pub use dry_run::{BlockRun, DryRun, Planned, Request as DryRunRequest, dry_run};
pub use gate::{CAPS_GATE, CreationCap, LIMITS_GATE, PAUSE_GATE, WorkflowLimit, WorkflowPause};

/// The name of the engine's cursor.
pub const CONSUMER: &str = "workflow-engine";

/// How often a link without any limit of its own or of the workflow may be
/// followed on one path, unless another link allows more: not every loop
/// through card events is a cycle the definition check can see.
pub const DEFAULT_ROUNDS: i64 = 10;

const DAY_MILLIS: i64 = 86_400_000;
const MINUTE_MILLIS: i64 = 60_000;

/// What the engine asks of the runner: start the agent of a node on a card.
pub struct StartNode<'a> {
    pub agent_id: i64,
    pub project: &'a str,
    pub number: i64,
    /// The newest event of the firing: starting twice for it is one run.
    /// Absent for a plan check.
    pub trigger_event_id: Option<i64>,
    /// The actor of that event.
    pub actor: Option<i64>,
    pub context_name: Option<&'a str>,
    /// To be written on the run with [`mark_run`] before its first message is
    /// rendered.
    pub mark: Mark<'a>,
    /// The comment to answer: the run only advises (see [`crate::questions`]),
    /// and is to be made with [`runs::create_question_run`].
    pub question: Option<i64>,
}

/// Which workflow, node and link started a run.
#[derive(Debug, Clone, Copy)]
pub struct Mark<'a> {
    pub workflow_id: i64,
    pub version: i64,
    /// Absent for a `start_agent` block.
    pub node: Option<&'a str>,
    pub link: &'a str,
    /// Links of this workflow followed to get here, this one included.
    pub round: i64,
    pub message: &'a str,
    /// The validated plan version the run starts from; for a plan check, the
    /// version to check.
    pub plan_version: Option<&'a str>,
    /// The items of a batch run, shown after the node's message.
    pub batch: Option<&'a str>,
}

/// Starts runs inside the firing's transaction. The caller launches the runs
/// [`step`] returns once that transaction has committed.
pub trait NodeStarter {
    fn start_node(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartNode<'_>,
    ) -> Result<runs::Created, StoreError>;
}

/// What one [`step`] did.
#[derive(Debug, Default)]
pub struct Step {
    /// There may be more to do at once.
    pub more: bool,
    pub started: Vec<runs::Created>,
}

/// The link and node as they were when the event matched.
#[derive(Debug, Serialize, Deserialize)]
struct Body {
    link: Link,
    /// The node the link acts for: its target, else its source.
    node: Option<Node>,
    #[serde(default)]
    origin: Origin,
    /// The comment that told a person this firing hit a limit or was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comment_id: Option<i64>,
    /// The id of the card this firing created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_issue: Option<i64>,
    /// The person who confirmed this firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_by: Option<i64>,
    /// For a block acting as a rule: the firing whose work it answered. Runs
    /// it sets off are that firing's, as those of a rule were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    behind: Option<i64>,
    /// The blocks after `link`, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chain: Vec<Link>,
    /// The test this firing queued and what follows its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test: Option<Test>,
    /// For a block of a branch: the revision whose test led here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tested: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Test {
    run_id: i64,
    /// As the block found them when the test was queued.
    branches: Vec<Vec<Link>>,
    /// The card as the firing left it: a branch does not act on one that was
    /// moved or reassigned while the test ran.
    column_id: i64,
    assignee: Option<i64>,
}

impl Body {
    /// What this firing applies: its link and the blocks joined to it.
    fn segment(&self) -> impl Iterator<Item = &Link> {
        std::iter::once(&self.link).chain(self.chain.iter().take_while(|l| l.joined()))
    }

    fn starts_card_team(&self) -> bool {
        self.segment().any(
            |l| matches!(&l.action, LinkAction::StartAgent { agent, .. } if agent == CARD_TEAM),
        )
    }
}

/// The way through the links that led to a firing.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Origin {
    /// The first firing of this workflow run; absent when this one is it.
    root: Option<i64>,
    /// The links followed before this one, oldest first, each written by
    /// [`step_key`]. It crosses workflows, so two cannot feed each other
    /// without end.
    path: Vec<String>,
    /// The end of `path` made of firings which took over a rule, each writing
    /// the event of the next itself: the chain a rule sees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    direct: Vec<String>,
}

fn step_key(workflow_id: i64, link_key: &str) -> String {
    format!("{workflow_id}/{link_key}")
}

/// The workflow runs that may have caused `event`. A person's action starts
/// afresh; anything else is traced to runs of any workflow as widely as
/// possible, because a missed cause is a loop without an end.
fn causing_runs(conn: &Connection, event: &Event, issue_id: i64) -> Result<Vec<i64>, StoreError> {
    if event.entity_kind == "run" {
        let own: Option<i64> = conn
            .query_row(
                "SELECT id FROM run WHERE id = ?1 AND workflow_id IS NOT NULL",
                [event.entity_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(run) = own {
            return Ok(vec![run]);
        }
    }
    if let Some(actor) = event.actor {
        if is_person(conn, actor)? {
            return Ok(Vec::new());
        }
        // The agent's runs on this card; without one it is acting on another
        // card, or on one it just made, and any of its runs may be the cause.
        let mut stmt = conn.prepare(
            "SELECT r.id, r.issue_id = ?3 FROM run r JOIN agent a ON a.id = r.agent_id
             WHERE r.workflow_id IS NOT NULL AND a.user_id = ?1 AND r.created <= ?2
               AND (r.finished IS NULL OR r.finished >= ?2)
               AND r.workflow_link IS NOT '' AND r.question_id IS NULL
             ORDER BY r.issue_id = ?3 DESC, r.id DESC LIMIT 20",
        )?;
        let active = stmt
            .query_map(params![actor, event.created, issue_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(&(first, here)) = active.first() {
            return Ok(if here {
                vec![first]
            } else {
                active.into_iter().map(|(run, _)| run).collect()
            });
        }
    }
    // The card's latest workflow run, unless a person has acted on the card
    // since it was created. A gate override is not acting on the card: it lets
    // the path go on, so it must not start it afresh.
    let latest: Option<i64> = conn
        .query_row(
            "SELECT r.id FROM run r
             WHERE r.workflow_id IS NOT NULL AND r.issue_id = ?1
               AND r.workflow_link IS NOT '' AND r.question_id IS NULL AND NOT EXISTS (
                 SELECT 1 FROM event e JOIN user u ON u.id = e.actor_id
                 WHERE u.kind = 'human' AND e.entity_kind = 'issue' AND e.entity_id = ?1
                   AND e.id <= ?2 AND e.kind NOT LIKE 'gate.%'
                   AND e.id > COALESCE((SELECT MIN(c.id) FROM event c
                        WHERE c.entity_kind = 'run' AND c.entity_id = r.id), 0))
             ORDER BY r.id DESC LIMIT 1",
            params![issue_id, event.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(latest.into_iter().collect())
}

/// The firing run `?1` is on: the one that started it, else the one behind the
/// event which did (a delegation, say).
const FIRING_OF_RUN: &str = "COALESCE(
    -- A batch run has several: the longest way counts.
    (SELECT id FROM workflow_firing WHERE run_id = ?1
     ORDER BY json_array_length(body_json, '$.origin.path') DESC, id LIMIT 1),
    (SELECT w.firing_id FROM run r
     JOIN workflow_firing_event w
       ON w.workflow_id = 0 AND w.link_key IN ('', '>') AND w.event_id = r.trigger_event_id
     WHERE r.id = ?1))";

fn way_to_run(conn: &Connection, run_id: i64) -> Result<Option<Origin>, StoreError> {
    way_through(conn, &format!("id = {FIRING_OF_RUN}"), [run_id])
}

fn firing_of_run(conn: &Connection, run_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn.query_row(&format!("SELECT {FIRING_OF_RUN}"), [run_id], |r| r.get(0))?)
}

/// The firing whose work `event` is, if any.
pub(crate) fn firing_behind(conn: &Connection, event: &Event) -> Result<Option<i64>, StoreError> {
    let written: Option<i64> = conn
        .query_row(
            "SELECT firing_id FROM workflow_firing_event
             WHERE workflow_id = 0 AND link_key IN ('', '>') AND event_id = ?1",
            [event.id],
            |r| r.get(0),
        )
        .optional()?;
    match written {
        None if event.entity_kind == "run" => firing_of_run(conn, event.entity_id),
        found => Ok(found),
    }
}

/// The firing whose work a rule answering `event` takes part in: the one behind
/// the event, or behind the rules which passed it on. A rule itself is none.
fn answered(conn: &Connection, event: &Event) -> Result<Option<i64>, StoreError> {
    let Some(firing) = firing_behind(conn, event)? else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT f.id FROM workflow_firing f LEFT JOIN workflow w ON w.id = f.workflow_id
             WHERE f.id = COALESCE((SELECT json_extract(body_json, '$.behind')
                                    FROM workflow_firing WHERE id = ?1), ?1)
               AND (w.from_rule_version IS NULL OR w.from_rule_version <> w.version)",
            [firing],
            |r| r.get(0),
        )
        .optional()?)
}

/// Puts the events `first..=last`, which came out of a firing's work without
/// being its own writes (`>`), on its path: the runs they set off are then runs
/// of its workflow. An event already on a path keeps it.
pub(crate) fn follow(
    tx: &Transaction<'_>,
    firing: i64,
    first: i64,
    last: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
         SELECT 0, '>', e.id, ?1 FROM event e
         WHERE e.id >= ?2 AND e.id <= ?3 AND NOT EXISTS (
             SELECT 1 FROM workflow_firing_event w
             WHERE w.workflow_id = 0 AND w.link_key IN ('', '>') AND w.event_id = e.id)",
        params![firing, first, last],
    )?;
    Ok(())
}

/// [`follow`] for what a call made with the key of run `run_id` wrote after
/// event `before`.
pub(crate) fn follow_run(tx: &Transaction<'_>, run_id: i64, before: i64) -> Result<(), StoreError> {
    let last = events::latest_event_id(tx)?;
    if last > before
        && let Some(firing) = firing_of_run(tx, run_id)?
    {
        follow(tx, firing, before.saturating_add(1), last)?;
    }
    Ok(())
}

pub(crate) fn is_person(conn: &Connection, user_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM user WHERE id = ?1 AND kind = 'human')",
        [user_id],
        |r| r.get(0),
    )?)
}

/// The way to the firing found by `filter`, that firing's link included.
fn way_through(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Option<Origin>, StoreError> {
    let parent: Option<(i64, i64, String, String, bool)> = conn
        .query_row(
            &format!(
                "SELECT id, workflow_id, link_key, body_json,
                        EXISTS (SELECT 1 FROM workflow w WHERE w.id = workflow_firing.workflow_id
                                AND w.from_rule_version IS NOT NULL)
                 FROM workflow_firing WHERE {filter}"
            ),
            args,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((id, workflow_id, link, body, rule)) = parent else {
        return Ok(None);
    };
    let mut origin = serde_json::from_str::<Body>(&body)?.origin;
    origin.root.get_or_insert(id);
    let step = step_key(workflow_id, &link);
    if rule {
        origin.direct.push(step.clone());
    } else {
        origin.direct.clear();
    }
    origin.path.push(step);
    Ok(Some(origin))
}

/// The rules which had caused `event` before they became workflows, as the
/// steps of those workflows: the events they wrote and the runs they started
/// still count against the loop limits.
fn carried_chain(conn: &Connection, event: &Event) -> Result<Vec<String>, StoreError> {
    let mut chains: Vec<String> = Vec::new();
    let mut read = |sql: &str, id: i64| -> Result<(), StoreError> {
        let mut stmt = conn.prepare(sql)?;
        for chain in stmt.query_map([id], |r| r.get::<_, String>(0))? {
            chains.push(chain?);
        }
        Ok(())
    };
    read(
        "SELECT chain FROM automation_origin WHERE event_id = ?1",
        event.id,
    )?;
    if event.entity_kind == "run" {
        read(
            "SELECT chain FROM automation_run_origin WHERE run_id = ?1",
            event.entity_id,
        )?;
    }
    if event.kind == crate::initiatives::COMPLETED_KIND && event.entity_kind == "initiative" {
        read(
            "SELECT o.chain FROM issue i
             JOIN event e ON e.entity_kind = 'issue' AND e.entity_id = i.id
                         AND e.kind = 'issue.created'
             JOIN automation_origin o ON o.event_id = e.id
             WHERE i.initiative_id = ?1 AND i.archived = 0",
            event.entity_id,
        )?;
    }
    let mut steps = Vec::new();
    for chain in chains {
        for rule in serde_json::from_str::<Vec<i64>>(&chain)? {
            let workflow: Option<i64> = conn
                .query_row(
                    "SELECT workflow_id FROM workflow_rule WHERE rule_id = ?1",
                    [rule],
                    |r| r.get(0),
                )
                .optional()?;
            // A deleted rule still makes the chain one deeper.
            let step = match workflow {
                Some(id) => step_key(id, "step-1"),
                None => step_key(0, &rule.to_string()),
            };
            if !steps.contains(&step) {
                steps.push(step);
            }
        }
    }
    Ok(steps)
}

/// [`traced`], with what the rules had recorded.
fn origin_of(
    conn: &Connection,
    event: &Event,
    issue_id: Option<i64>,
) -> Result<Origin, StoreError> {
    let mut origin = traced(conn, event, issue_id)?;
    let mut direct = carried_chain(conn, event)?;
    if !direct.is_empty() {
        for step in origin.direct {
            if !direct.contains(&step) {
                direct.push(step);
            }
        }
        origin.direct = direct;
    }
    Ok(origin)
}

/// `issue_id` is absent for an event without a card, which no run or card
/// write can have caused.
fn traced(conn: &Connection, event: &Event, issue_id: Option<i64>) -> Result<Origin, StoreError> {
    let written = way_through(
        conn,
        "id = (SELECT firing_id FROM workflow_firing_event
               WHERE workflow_id = 0 AND link_key = '' AND event_id = ?1)",
        [event.id],
    )?;
    if let Some(origin) = written {
        return Ok(origin);
    }
    let mut ways = Vec::new();
    // As for a rule, besides its own writes only the end of a run it started
    // and the completion of an initiative it made a card in carry its chain.
    let mut direct: Vec<String> = Vec::new();
    if event.entity_kind == "run"
        && let Some(way) = way_through(conn, "run_id = ?1", [event.entity_id])?
    {
        direct = way.direct;
    }
    if let Some(issue_id) = issue_id {
        for run_id in causing_runs(conn, event, issue_id)? {
            ways.extend(way_to_run(conn, run_id)?);
        }
    }
    let person = match event.actor {
        Some(actor) => is_person(conn, actor)?,
        None => false,
    };
    // Something else (an automation, say) may be answering what a board action
    // did to this card.
    let by_write = if person || event.entity_kind == "run" || issue_id.is_none() {
        None
    } else {
        way_through(
            conn,
            "id = (SELECT w.firing_id FROM event e
                   JOIN workflow_firing_event w
                     ON w.workflow_id = 0 AND w.link_key = '' AND w.event_id = e.id
                   WHERE e.entity_kind = 'issue' AND e.entity_id = ?1 AND e.id <= ?2
                     AND NOT EXISTS (
                         SELECT 1 FROM event h JOIN user u ON u.id = h.actor_id
                         WHERE u.kind = 'human' AND h.entity_kind = 'issue'
                           AND h.entity_id = ?1 AND h.id > e.id AND h.id <= ?2
                           AND h.kind NOT LIKE 'gate.%')
                   ORDER BY e.id DESC LIMIT 1)",
            params![issue_id, event.id],
        )?
    };
    ways.extend(way_through(
        conn,
        "id = (SELECT firing_id FROM workflow_firing_event
               WHERE workflow_id = 0 AND link_key = '>' AND event_id = ?1)",
        [event.id],
    )?);
    // Whoever finishes them, an initiative completes again through the cards
    // links made in it: that completion is caused by those links.
    if event.kind == crate::initiatives::COMPLETED_KIND && event.entity_kind == "initiative" {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT w.firing_id
             FROM issue i
             JOIN event e ON e.entity_kind = 'issue' AND e.entity_id = i.id
                         AND e.kind = 'issue.created'
             JOIN workflow_firing_event w
               ON w.workflow_id = 0 AND w.link_key = '' AND w.event_id = e.id
             WHERE i.initiative_id = ?1 AND i.archived = 0",
        )?;
        let firings = stmt
            .query_map([event.entity_id], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for firing in firings {
            if let Some(way) = way_through(conn, "id = ?1", [firing])? {
                for step in &way.direct {
                    if !direct.contains(step) {
                        direct.push(step.clone());
                    }
                }
                ways.push(way);
            }
        }
    }
    // The longest way, so that a missed cause cannot shorten a loop.
    ways.extend(by_write);
    let mut origin = ways
        .into_iter()
        .max_by_key(|o| o.path.len())
        .unwrap_or_default();
    origin.direct = direct;
    Ok(origin)
}

/// The round of a run reached over `origin`: the links of the workflow followed
/// to get there, the last one included.
fn round_of(workflow_id: i64, origin: &Origin) -> i64 {
    let own = format!("{workflow_id}/");
    let followed = origin.path.iter().filter(|k| k.starts_with(&own));
    i64::try_from(followed.count()).map_or(i64::MAX, |n| n.saturating_add(1))
}

/// Makes a run started by what a firing wrote (a delegation, a mention in a
/// comment), or by what came out of its work (a hand-on, an automation's
/// answer), a run of that workflow, so that its limits count it and what it
/// does is on the firing's path. Its first message stays the ordinary one.
pub(crate) fn inherit_mark(
    tx: &Transaction<'_>,
    run_id: i64,
    trigger_event_id: i64,
) -> Result<(), StoreError> {
    let firing: Option<(i64, i64, String, String)> = tx
        .query_row(
            "SELECT f.workflow_id, f.workflow_version, f.link_key, f.body_json
             FROM workflow_firing_event w
             JOIN workflow_firing r ON r.id = w.firing_id
             JOIN workflow_firing f ON f.id = COALESCE(
                 CASE WHEN json_valid(r.body_json)
                      THEN json_extract(r.body_json, '$.behind') END, r.id)
             WHERE w.workflow_id = 0 AND w.link_key IN ('', '>') AND w.event_id = ?1",
            [trigger_event_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((workflow_id, version, link, body)) = firing else {
        return Ok(());
    };
    let body: Body = serde_json::from_str(&body)?;
    // What an action block set off has no node: the budgets count it and the
    // round limits follow it, but no node's rights narrow it.
    let node = body.node.as_ref().map(|n| &n.key);
    tx.execute(
        "UPDATE run SET workflow_id = ?1, workflow_version = ?2, workflow_node = ?3,
                        workflow_link = ?4, workflow_round = ?5,
                        plan_version = (SELECT validated_plan FROM workflow WHERE id = ?1)
         WHERE id = ?6",
        params![
            workflow_id,
            version,
            node,
            link,
            round_of(workflow_id, &body.origin),
            run_id
        ],
    )?;
    Ok(())
}

/// How many runs the runner will start for the events after `after`.
fn runs_asked(conn: &Connection, mut after: i64) -> Result<i64, StoreError> {
    let mut asked = 0_i64;
    loop {
        let limit = Some(events::MAX_LIMIT);
        let found = events::read_events(conn, after, limit, &EventFilter::default())?;
        let Some(last) = found.last() else {
            return Ok(asked);
        };
        after = last.id;
        for event in &found {
            asked = asked.saturating_add(runs_of(conn, event)?);
        }
    }
}

fn runs_of(conn: &Connection, event: &Event) -> Result<i64, StoreError> {
    let asked = crate::agents::triggers_for_event(conn, event)?.len();
    Ok(i64::try_from(asked).unwrap_or(i64::MAX))
}

/// The runs the workflow's firings asked for that the runner has yet to start:
/// all of them, and those of the pass of work that began with firing `root`.
/// Without these, links acting in quick succession would all be under the
/// budget.
fn runs_coming(
    conn: &Connection,
    workflow_id: i64,
    root: Option<i64>,
) -> Result<(i64, i64), StoreError> {
    let mut stmt = conn.prepare(
        "SELECT e.id, MAX(COALESCE(f.id = ?2
                    OR json_extract(f.body_json, '$.origin.root') = ?2, 0))
         FROM event e
         JOIN workflow_firing_event w
           ON w.workflow_id = 0 AND w.link_key IN ('', '>') AND w.event_id = e.id
         JOIN workflow_firing f ON f.id = w.firing_id
         WHERE e.id > (SELECT last_event_id FROM consumer_cursor WHERE name = ?3)
           AND f.workflow_id = ?1 AND f.state = 'fired'
           AND (e.kind = 'mention.created'
                OR (w.link_key = '' AND e.kind IN ('issue.created', 'issue.updated')))
           AND NOT EXISTS (SELECT 1 FROM run r WHERE r.trigger_event_id = e.id)
         GROUP BY e.id",
    )?;
    let waiting = stmt
        .query_map(params![workflow_id, root, runs::CONSUMER], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let (mut day, mut pass) = (0_i64, 0_i64);
    for (id, in_pass) in waiting {
        let found = events::read_events(conn, id - 1, Some(1), &EventFilter::default())?;
        for event in found.iter().filter(|e| e.id == id) {
            let asked = runs_of(conn, event)?;
            day = day.saturating_add(asked);
            if in_pass {
                pass = pass.saturating_add(asked);
            }
        }
    }
    Ok((day, pass))
}

/// The limit that following `link` now, starting `starts` runs, would pass, in
/// words, and whether it clears by itself. The words name the limit and not the amount spent: one
/// comment per card and wording. A per-day budget clears as the day passes;
/// a round limit or a per-run budget holds for the rest of that pass of work.
fn limit_reached(
    conn: &Connection,
    now: i64,
    workflow: &Workflow,
    link_key: &str,
    matched: &Link,
    origin: &Origin,
    starts: i64,
) -> Result<Option<(String, Lasting)>, StoreError> {
    let definition = &workflow.definition;
    // The limits as they are now, so that a person can raise them.
    let own = definition
        .links
        .iter()
        .find(|l| l.key == link_key)
        .unwrap_or(matched)
        .round_limit;
    let rounds = own.or(definition.round_limit).unwrap_or_else(|| {
        definition
            .links
            .iter()
            .filter_map(|l| l.round_limit)
            .fold(DEFAULT_ROUNDS, i64::max)
    });
    let this = step_key(workflow.id, link_key);
    let followed = origin.path.iter().filter(|k| **k == this).count();
    if i64::try_from(followed).unwrap_or(i64::MAX) >= rounds {
        return Ok(Some((
            format!("round limit of link \"{link_key}\" reached ({rounds})"),
            Lasting::Permanent,
        )));
    }
    if starts == 0 {
        return Ok(None);
    }
    let budget = &definition.budget;
    let spent = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, i64)> {
        Ok((row.get(0)?, row.get(1)?))
    };
    let (day_runs, day_cost) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(cost_micros), 0) FROM run
         WHERE workflow_id = ?1 AND created > ?2",
        params![workflow.id, now.saturating_sub(DAY_MILLIS)],
        spent,
    )?;
    let (pass_runs, pass_cost) = match origin.root {
        Some(root) => conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(cost_micros), 0) FROM run
             WHERE workflow_id = ?1 AND id IN (
                 SELECT run_id FROM workflow_firing
                 WHERE (id = ?2 OR json_extract(body_json, '$.origin.root') = ?2)
                   AND run_id IS NOT NULL
                 UNION
                 SELECT r.id FROM workflow_firing f
                 JOIN workflow_firing_event w
                   ON w.firing_id = f.id AND w.workflow_id = 0 AND w.link_key IN ('', '>')
                 JOIN run r ON r.trigger_event_id = w.event_id
                 WHERE f.id = ?2 OR json_extract(f.body_json, '$.origin.root') = ?2)",
            params![workflow.id, root],
            spent,
        )?,
        None => (0, 0),
    };
    let (day_coming, pass_coming) = runs_coming(conn, workflow.id, origin.root)?;
    let day_runs = day_runs.saturating_add(day_coming);
    let pass_runs = pass_runs.saturating_add(pass_coming);
    let budgets = [
        (
            "max_runs_per_day",
            budget.max_runs_per_day,
            day_runs,
            Lasting::Temporary,
        ),
        (
            "max_cost_micros_per_day",
            budget.max_cost_micros_per_day,
            day_cost,
            Lasting::Temporary,
        ),
        (
            "max_runs_per_workflow_run",
            budget.max_runs_per_workflow_run,
            pass_runs,
            Lasting::Permanent,
        ),
        (
            "max_cost_micros_per_workflow_run",
            budget.max_cost_micros_per_workflow_run,
            pass_cost,
            Lasting::Permanent,
        ),
    ];
    Ok(budgets.into_iter().find_map(|(name, max, used, lasting)| {
        let max = max?;
        // Each run takes one of a run budget; a cost is known only afterwards.
        let wanted = if name.starts_with("max_runs") {
            starts
        } else {
            1
        };
        (used.saturating_add(wanted) > max)
            .then(|| (format!("budget {name} reached ({max})"), lasting))
    }))
}

/// Tells people on the card that a link did not act, once per card and reason.
fn report(
    tx: &Transaction<'_>,
    now: i64,
    due: &Due,
    state: &str,
    reason: &str,
) -> Result<(), StoreError> {
    // Only a firing that did comment counts: a refused run start records the
    // same reason without telling anyone.
    let told: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing
                        WHERE workflow_id = ?1 AND issue_id = ?2 AND state = ?3
                          AND reason = ?4 AND id <> ?5
                          AND json_extract(body_json, '$.comment_id') IS NOT NULL)",
        params![due.workflow_id, due.issue_id, state, reason, due.id],
        |r| r.get(0),
    )?;
    if told {
        return Ok(());
    }
    let (number, workflow): (i64, String) = tx.query_row(
        "SELECT i.number, f.workflow_name FROM workflow_firing f
         JOIN issue i ON i.id = f.issue_id WHERE f.id = ?1",
        [due.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let assignee: Option<String> = tx
        .query_row(
            "SELECT u.name FROM issue i JOIN user u ON u.id = COALESCE(
                 (SELECT h.personal_of FROM human_team h WHERE h.user_id = i.assignee_id),
                 i.assignee_id)
             WHERE i.id = ?1 AND u.kind = 'human'",
            [due.issue_id],
            |r| r.get(0),
        )
        .optional()?;
    let mention = assignee.map(|n| format!("@{n} ")).unwrap_or_default();
    let link = &due.link_key;
    let body = if state == "stopped_limit" {
        format!(
            "{mention}Waiting for a person: workflow \"{workflow}\" stopped at link \"{link}\": \
             {reason}. Raise the limit in the workflow or take the card over."
        )
    } else {
        format!(
            "{mention}Workflow \"{workflow}\" was refused at link \"{link}\": {reason}. \
             It will not try this again by itself."
        )
    };
    let actor = crate::automations::actor_principal(tx, now)?;
    let comment = comments::add_comment(
        tx,
        now,
        &actor,
        &due.project,
        number,
        NewComment { body, parent: None },
    )?;
    tx.execute(
        "UPDATE workflow_firing SET body_json = json_set(body_json, '$.comment_id', ?1)
         WHERE id = ?2",
        params![comment.id, due.id],
    )?;
    Ok(())
}

/// Whether `event` is about a comment [`report`] wrote. Neither links nor
/// automations may answer it: the note's event is on the stopped path, so a run
/// started in answer would be one past the limit the note reports.
pub(crate) fn is_own_note(
    conn: &Connection,
    project_id: i64,
    event: &Event,
) -> Result<bool, StoreError> {
    let Some(comment) = event.payload["comment_id"].as_i64() else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing
                        WHERE project_id = ?1 AND state IN ('stopped_limit', 'refused')
                          AND json_extract(body_json, '$.comment_id') = ?2)",
        [project_id, comment],
        |r| r.get(0),
    )?)
}

/// Marks the card as waiting for a person and tells people, unless it already
/// waits for the same workflow and reason.
fn raise_marker(tx: &Transaction<'_>, now: i64, due: &Due, reason: &str) -> Result<(), StoreError> {
    let open: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing
                        WHERE COALESCE(issue_id, 0) = ?1 AND initiative_id IS ?4
                          AND marker = 'open' AND workflow_id = ?2 AND reason = ?3)",
        params![due.issue_id, due.workflow_id, reason, due.initiative],
        |r| r.get(0),
    )?;
    if open {
        return Ok(());
    }
    tx.execute(
        "UPDATE workflow_firing SET marker = 'open' WHERE id = ?1",
        [due.id],
    )?;
    crate::notifications::add_for_firing(tx, now, due.id, "workflow_limit")
}

/// Takes down the markers of a workflow whose definition a person changed, or
/// which is gone. The caller's workflow event records the change.
pub(crate) fn resolve_markers(tx: &Transaction<'_>, workflow_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workflow_firing SET marker = 'resolved'
         WHERE workflow_id = ?1 AND marker = 'open'",
        [workflow_id],
    )?;
    Ok(())
}

pub fn mark_run(tx: &Transaction<'_>, run_id: i64, mark: &Mark<'_>) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET workflow_id = ?1, workflow_version = ?2, workflow_node = ?3,
                        workflow_link = ?4, workflow_round = ?5, workflow_message = ?6,
                        plan_version = ?8, workflow_batch = ?9
         WHERE id = ?7",
        params![
            mark.workflow_id,
            mark.version,
            mark.node,
            mark.link,
            mark.round,
            mark.message,
            run_id,
            mark.plan_version,
            mark.batch
        ],
    )?;
    Ok(())
}

/// The list of items of a batch run.
pub fn batch_message(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    let list: Option<Option<String>> = conn
        .query_row(
            "SELECT workflow_batch FROM run WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(list.flatten())
}

/// The first-message layer of the node that started the run, if it has one.
pub fn node_message(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    let message: Option<Option<String>> = conn
        .query_row(
            "SELECT workflow_message FROM run WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(message.flatten().filter(|m| !m.trim().is_empty()))
}

pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

/// Takes the next event after the cursor, or, when caught up, decides the
/// oldest due firing. One of the two per transaction.
pub fn step(tx: &Transaction<'_>, now: i64, starter: &dyn NodeStarter) -> Result<Step, StoreError> {
    step_with(tx, now, Settings::default(), starter)
}

/// What the server is set to.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// Follow the links of nodes. Action blocks run either way.
    pub agent_steps: bool,
    /// The chain and rate limits of workflows that took over a rule.
    pub rule_limits: automations::Limits,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            agent_steps: true,
            rule_limits: automations::Limits::default(),
        }
    }
}

/// [`step`] as the server is set.
pub fn step_with(
    tx: &Transaction<'_>,
    now: i64,
    settings: Settings,
    starter: &dyn NodeStarter,
) -> Result<Step, StoreError> {
    // A rule judges an event only after what the one before it set off has
    // acted, so what took over a rule fires before the next event is read.
    if let Some(due) = next_due(tx, now, settings.agent_steps, true)? {
        return fire(tx, now, settings, starter, due);
    }
    // What the rules had not handled when they became workflows goes first.
    if hand_over(tx, now)?
        || ingest(tx, now, settings.agent_steps)?
        || workflow_check::settle(tx, now)?
    {
        return Ok(Step {
            more: true,
            started: Vec::new(),
        });
    }
    // Every due firing first, so that a batch takes all that is there.
    match next_due(tx, now, settings.agent_steps, false)? {
        Some(due) => fire(tx, now, settings, starter, due),
        None if settings.agent_steps => batch::start_due(tx, now, starter),
        None => Ok(Step::default()),
    }
}

/// A firing whose link is an action block, as [`Link::is_block`] has it.
const BLOCK_FIRING: &str = "CASE WHEN json_valid(f.body_json) THEN
        json_extract(f.body_json, '$.link.from') IS NULL
        AND json_extract(f.body_json, '$.link.to') IS NULL
        AND json_extract(f.body_json, '$.link.action.kind') NOT IN ('start_node', 'delegate')
    ELSE 0 END";

/// Ends what the blocks of a workflow matched and have not done, for the
/// upgrade which must not let them act on it.
pub(crate) fn skip_pending_blocks(
    tx: &Transaction<'_>,
    now: i64,
    workflow_id: i64,
) -> Result<(), StoreError> {
    const REASON: &str = "matched before an upgrade, when the workflow engine was off";
    let found: Vec<(i64, i64, String, i64)> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT f.id, f.project_id, f.link_key, f.latest_event_id FROM workflow_firing f
             WHERE f.workflow_id = ?1 AND f.state = 'pending' AND {BLOCK_FIRING}
             ORDER BY f.id"
        ))?;
        stmt.query_map([workflow_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?
    };
    for (id, project_id, link, event_id) in found {
        tx.execute(
            "UPDATE workflow_firing SET state = 'skipped_stale', reason = ?1, decided = ?2
             WHERE id = ?3",
            params![REASON, now, id],
        )?;
        emit_as(
            tx,
            now,
            None,
            Some(project_id),
            "workflow",
            workflow_id,
            "workflow.skipped",
            &json!({
                "firing_id": id,
                "link": link,
                "event_id": event_id,
                "state": "skipped_stale",
                "reason": REASON,
                "run_id": null,
            }),
        )?;
    }
    Ok(())
}

fn ingest(tx: &Transaction<'_>, now: i64, agent_steps: bool) -> Result<bool, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let live: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow WHERE enabled = 1)",
        [],
        |r| r.get(0),
    )?;
    if !live {
        let latest = events::latest_event_id(tx)?;
        if latest > cursor.last_event_id {
            events::ack_background(tx, now, CONSUMER, latest)?;
        }
        return Ok(false);
    }
    let next = events::read_events(tx, cursor.last_event_id, Some(1), &EventFilter::default())?;
    let Some(event) = next.first() else {
        return Ok(false);
    };
    match_event(tx, now, event, agent_steps, false)?;
    events::ack_background(tx, now, CONSUMER, event.id)?;
    Ok(true)
}

/// Takes one of the events the rules had not handled for the workflows made of
/// them, which the engine had already read. Their cursor is the rules' own, so
/// retention keeps what is still to come.
fn hand_over(tx: &Transaction<'_>, now: i64) -> Result<bool, StoreError> {
    let through: Option<i64> = tx
        .query_row(
            "SELECT through_event FROM rule_handover WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(through) = through else {
        return Ok(false);
    };
    let cursor = events::get_cursor(tx, automations::CONSUMER)?;
    let next = events::read_events(tx, cursor.last_event_id, Some(1), &EventFilter::default())?;
    match next.first().filter(|e| e.id <= through) {
        Some(event) => {
            match_event(tx, now, event, false, true)?;
            events::ack_background(tx, now, automations::CONSUMER, event.id)?;
        }
        None => {
            tx.execute("DELETE FROM rule_handover", [])?;
            tx.execute(
                "DELETE FROM consumer_cursor WHERE name = ?1",
                [automations::CONSUMER],
            )?;
        }
    }
    Ok(true)
}

/// A card as the engine compares it between the event and the action.
struct Card {
    number: i64,
    column_id: i64,
    assignee: Option<i64>,
    archived: bool,
}

fn card(conn: &Connection, issue_id: i64) -> Result<Option<Card>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT number, column_id, assignee_id, archived <> 0 FROM issue WHERE id = ?1",
            [issue_id],
            |r| {
                Ok(Card {
                    number: r.get(0)?,
                    column_id: r.get(1)?,
                    assignee: r.get(2)?,
                    archived: r.get(3)?,
                })
            },
        )
        .optional()?)
}

fn issue_of(conn: &Connection, event: &Event) -> Result<Option<i64>, StoreError> {
    match event.entity_kind.as_str() {
        "issue" => Ok(Some(event.entity_id)),
        "run" => Ok(conn
            .query_row(
                "SELECT issue_id FROM run WHERE id = ?1",
                [event.entity_id],
                |r| r.get(0),
            )
            .optional()?),
        _ => Ok(None),
    }
}

/// Whether the card carries the workflow's hold label.
pub(crate) fn held(
    conn: &Connection,
    issue_id: i64,
    workflow: &Workflow,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM issue_label WHERE issue_id = ?1 AND label_id = ?2)",
        params![issue_id, workflow.definition.hold_label],
        |r| r.get(0),
    )?)
}

/// Whether `event` belongs to the work of node `from`: for a run event, a run
/// the node started; otherwise something the node's agent did on a card whose
/// latest run of this workflow is the node's.
fn comes_from(
    conn: &Connection,
    workflow: &Workflow,
    from: &str,
    event: &Event,
    issue_id: i64,
) -> Result<bool, StoreError> {
    let node = workflow.definition.nodes.iter().find(|n| n.key == from);
    if event.entity_kind == "run" {
        // A node's comment may wake another agent: that run carries the node's
        // markers for the limits, but is not the node's work.
        return Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM run r
                 JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
                 WHERE r.id = ?1 AND r.workflow_id = ?2 AND r.workflow_node = ?3
                   AND (u.name = ?4 COLLATE NOCASE
                        OR EXISTS (SELECT 1 FROM workflow_firing f
                               WHERE f.run_id IN (r.id, r.restart_of))))",
            params![event.entity_id, workflow.id, from, node.map(|n| &n.agent)],
            |r| r.get(0),
        )?);
    }
    let Some(node) = node else {
        return Ok(false);
    };
    // As for a run event, a run handed on to another agent is not a node's work.
    let latest: Option<(String, i64)> = conn
        .query_row(
            "SELECT r.workflow_node, a.user_id FROM run r
             JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
             WHERE r.workflow_id = ?1 AND r.issue_id = ?2 AND r.workflow_link IS NOT ''
               AND r.question_id IS NULL
               AND (EXISTS (SELECT 1 FROM workflow_firing f
                            WHERE f.run_id IN (r.id, r.restart_of))
                    OR EXISTS (SELECT 1 FROM json_each(?3) n
                               WHERE json_extract(n.value, '$.key') = r.workflow_node
                                 AND u.name = json_extract(n.value, '$.agent') COLLATE NOCASE))
             ORDER BY r.id DESC LIMIT 1",
            params![
                workflow.id,
                issue_id,
                serde_json::to_string(&workflow.definition.nodes)?
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(latest.is_some_and(|(key, user)| key == node.key && event.actor == Some(user)))
}

/// Events that set no link off whatever it says.
fn ignored(conn: &Connection, project_id: i64, event: &Event) -> Result<bool, StoreError> {
    if event.kind.starts_with("workflow.") || crate::projects::is_imported(&event.payload) {
        return Ok(true);
    }
    // A task an agent proposed, and the link it is made with, wait for a person.
    if matches!(event.kind.as_str(), "issue.created" | "link.added")
        && !event.payload["proposal"].is_null()
    {
        return Ok(true);
    }
    // The engine's own notes about limits, refusals and plan checks must not
    // set links off.
    if is_own_note(conn, project_id, event)? {
        return Ok(true);
    }
    let Some(comment) = event.payload["comment_id"].as_i64() else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_plan_comment WHERE comment_id = ?1)",
        [comment],
        |r| r.get(0),
    )?)
}

/// A plan check is the engine's own business: its run sets no link off.
fn is_check_run(conn: &Connection, event: &Event) -> Result<bool, StoreError> {
    if event.entity_kind != "run" {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE id = ?1 AND workflow_link IS ?2)",
        params![event.entity_id, workflow_check::CHECK_LINK],
        |r| r.get(0),
    )?)
}

fn match_event(
    tx: &Transaction<'_>,
    now: i64,
    event: &Event,
    agent_steps: bool,
    rules_only: bool,
) -> Result<(), StoreError> {
    let Some(project_id) = event.project_id else {
        return Ok(());
    };
    if ignored(tx, project_id, event)? {
        return Ok(());
    }
    // A question only answers: neither its run nor its answer sets anything
    // off.
    if (event.entity_kind == "run" && crate::questions::is_question(tx, event.entity_id)?)
        || (event.kind == "comment.created"
            && (event.payload["answer"].is_i64() || event.payload["asks"].is_string()))
    {
        return Ok(());
    }
    let key: String = tx.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
        r.get(0)
    })?;
    // For rules only, everything else has seen this event.
    let matched = || -> Result<Vec<Workflow>, StoreError> {
        let mut found = workflows::enabled_workflows(tx, &key)?;
        found.retain(|w| !rules_only || w.unbudgeted());
        Ok(found)
    };
    // Before matching, so that the event which pauses a workflow is held too.
    for workflow in workflows::enabled_workflows(tx, &key)? {
        if (agent_steps
            || workflow
                .definition
                .links
                .iter()
                .any(|l| l.is_block() && !l.declares()))
            && !workflow.unbudgeted()
        {
            workflow_auto_pause::check(tx, now, &workflow, event)?;
        }
    }
    // Before matching, which asks how the run marked the card it ran on.
    if agent_steps && event.kind == "run.finished" {
        batch::settle(tx, now, &key, event)?;
        if event.entity_kind == "run" {
            idea_planner::run_ended(tx, now, event)?;
        }
    }
    if !rules_only && event.kind == "validation_run.finished" {
        follow_finished_test(tx, now, project_id, event.entity_id)?;
    }
    // Plan checks and planning cards set off only what acts as a rule.
    let mut engine_only = is_check_run(tx, event)?;
    // A planner link starts an agent step.
    let planning = agent_steps && event.entity_kind == "idea" && idea_planner::is_due(&event.kind);
    let (on, issue_id) = if planning {
        // The card is made only when a link would use it.
        let wanted = workflows::enabled_workflows(tx, &key)?.iter().any(|w| {
            w.definition
                .links
                .iter()
                .any(|l| idea_planner::is_trigger(&l.on))
        });
        let card = if wanted {
            idea_planner::card_for(tx, now, event)?
        } else {
            None
        };
        (idea_planner::TRIGGER, card)
    } else {
        let issue = issue_of(tx, event)?;
        if let Some(id) = issue {
            engine_only |= idea_planner::is_planning_card(tx, id)?;
        }
        (event.kind.as_str(), issue)
    };
    let Some(issue_id) = issue_id else {
        if event.kind == crate::initiatives::COMPLETED_KIND && event.entity_kind == "initiative" {
            match_completed(tx, now, project_id, event, agent_steps, matched()?)?;
        }
        return Ok(());
    };
    let Some(card) = card(tx, issue_id)? else {
        return Ok(());
    };
    for workflow in matched()? {
        let since: i64 = tx.query_row(
            "SELECT since_event FROM workflow WHERE id = ?1",
            [workflow.id],
            |r| r.get(0),
        )?;
        if event.id <= since
            || (engine_only && !workflow.unbudgeted())
            || held(tx, issue_id, &workflow)?
        {
            continue;
        }
        for link in workflow
            .definition
            .links
            .iter()
            .filter(|l| l.on == on || planning && idea_planner::is_trigger(&l.on))
            // Read by the validation triggers, not fired.
            .filter(|l| !l.declares())
            .filter(|l| !batch::is_failed_link(&workflow, l))
            .filter(|l| agent_steps || l.is_block())
        {
            if let Some(from) = &link.from
                && (!comes_from(tx, &workflow, from, event, issue_id)?
                    || batch::failed_here(tx, event, issue_id)?)
            {
                continue;
            }
            // A condition that cannot be read is left to the check when due,
            // which records why nothing happened.
            if matches!(
                crate::automations::condition_holds(tx, &link.condition, event),
                Ok(false)
            ) {
                continue;
            }
            let at = Target::Card(issue_id, &card);
            record(tx, now, project_id, &workflow, link, event, at)?;
        }
    }
    Ok(())
}

/// What a firing is about: a card, or a completed initiative that has none.
#[derive(Clone, Copy)]
enum Target<'a> {
    Card(i64, &'a Card),
    Initiative(i64),
    /// A card, for a block that waits or asks after the blocks before it: with
    /// the way to it and the blocks after it.
    Follower(i64, &'a Card, &'a Origin, &'a [Link], Option<i64>),
}

/// A completed initiative: each enabled workflow with a link on it records one
/// pending firing for the link. A paused workflow records it too and holds it,
/// as it holds the firings of cards. The card the link makes does not exist
/// yet, so nothing here looks at a card.
fn match_completed(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    event: &Event,
    agent_steps: bool,
    matched: Vec<Workflow>,
) -> Result<(), StoreError> {
    for workflow in matched {
        let since: i64 = tx.query_row(
            "SELECT since_event FROM workflow WHERE id = ?1",
            [workflow.id],
            |r| r.get(0),
        )?;
        if event.id <= since {
            continue;
        }
        for link in workflow
            .definition
            .links
            .iter()
            .filter(|l| l.on == crate::initiatives::COMPLETED_KIND && !l.declares())
            .filter(|l| agent_steps || l.is_block())
        {
            // A condition that cannot be read is left to the check when due,
            // which records why nothing happened.
            if matches!(
                crate::automations::condition_holds(tx, &link.condition, event),
                Ok(false)
            ) {
                continue;
            }
            let at = Target::Initiative(event.entity_id);
            record(tx, now, project_id, &workflow, link, event, at)?;
        }
    }
    Ok(())
}

fn record(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    workflow: &Workflow,
    link: &Link,
    event: &Event,
    at: Target<'_>,
) -> Result<(), StoreError> {
    let (issue_id, card, initiative_id) = match at {
        Target::Card(issue_id, card) | Target::Follower(issue_id, card, ..) => {
            (Some(issue_id), Some(card), None)
        }
        Target::Initiative(id) => (None, None, Some(id)),
    };
    let seen: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing_event
                        WHERE workflow_id = ?1 AND link_key = ?2 AND event_id = ?3)",
        params![workflow.id, link.key, event.id],
        |r| r.get(0),
    )?;
    if seen {
        return Ok(());
    }
    let node = link
        .to
        .as_ref()
        .or(link.from.as_ref())
        .and_then(|key| workflow.definition.nodes.iter().find(|n| &n.key == key))
        .cloned();
    let (origin, chain, tested) = match at {
        Target::Follower(_, _, way, chain, tested) => (way.clone(), chain.to_vec(), tested),
        _ => (
            origin_of(tx, event, issue_id)?,
            workflow.definition.followers(&link.key),
            None,
        ),
    };
    let mut body = Body {
        link: link.clone(),
        node,
        origin,
        chain,
        comment_id: None,
        created_issue: None,
        confirmed_by: None,
        behind: None,
        test: None,
        tested,
    };
    let settle = link.settle_millis();
    // While paused, even a link without a settle time collects its events.
    // So does one waiting for its plan to be checked.
    let checking: bool = tx.query_row(
        "SELECT validating_run IS NOT NULL FROM workflow WHERE id = ?1",
        [workflow.id],
        |r| r.get(0),
    )?;
    // A card waits for a batch at most once per link.
    let batched = link.action == LinkAction::StartNode
        && link
            .to
            .as_ref()
            .is_some_and(|to| batch::setting(workflow, to).is_some());
    // And one waiting for a team, or it would act once per event when it gets
    // one.
    let for_team = body.starts_card_team();
    let waiting: Option<(i64, String)> =
        if settle == 0 && workflow.paused.is_none() && !checking && !batched && !for_team {
            None
        } else {
            tx.query_row(
                "SELECT id, body_json FROM workflow_firing
             WHERE workflow_id = ?1 AND link_key = ?2 AND issue_id IS ?3
               AND initiative_id IS ?4 AND state = 'pending'
               -- What a person confirmed is not changed by later events.
               AND json_extract(body_json, '$.confirmed_by') IS NULL
             ORDER BY id LIMIT 1",
                params![workflow.id, link.key, issue_id, initiative_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        };
    // Joined events keep the longest way: a later one cannot shorten a loop.
    if let Some((_, earlier)) = &waiting {
        let earlier = serde_json::from_str::<Body>(earlier)?.origin;
        if earlier.path.len() > body.origin.path.len() {
            body.origin = earlier;
        }
    }
    let body = serde_json::to_string(&body)?;
    let firing = match waiting {
        // The due time stays: a busy card cannot put its action off for ever.
        Some((id, _)) => {
            tx.execute(
                "UPDATE workflow_firing
                 SET latest_event_id = ?1, events = events + 1, column_id = ?2,
                     assignee_id = ?3, workflow_version = ?4, body_json = ?5
                 WHERE id = ?6",
                params![
                    event.id,
                    card.map(|c| c.column_id),
                    card.and_then(|c| c.assignee),
                    workflow.version,
                    body,
                    id
                ],
            )?;
            id
        }
        None => {
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, assignee_id, body_json, state, initiative_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?12, 'pending', ?13)",
                params![
                    workflow.id,
                    workflow.definition.name,
                    workflow.version,
                    link.key,
                    project_id,
                    issue_id,
                    event.id,
                    now,
                    now.saturating_add(settle),
                    card.map(|c| c.column_id),
                    card.and_then(|c| c.assignee),
                    body,
                    initiative_id
                ],
            )?;
            tx.last_insert_rowid()
        }
    };
    tx.execute(
        "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![workflow.id, link.key, event.id, firing],
    )?;
    Ok(())
}

/// A firing keeps its blocks as they were when the event matched, so those
/// still to act (pending, or waiting for a person) take the new name too.
pub(crate) fn rename_webhook(
    tx: &Transaction<'_>,
    project_id: i64,
    old: &str,
    new: &str,
) -> Result<(), StoreError> {
    let open: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, body_json FROM workflow_firing
             WHERE project_id = ?1 AND (state IN ('pending', 'waiting')
                 OR (state = 'fired' AND CASE WHEN json_valid(body_json)
                     THEN json_extract(body_json, '$.test') END IS NOT NULL))",
        )?;
        stmt.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    for (id, text) in open {
        // An unreadable body fails when it is due; it must not stop a rename.
        let Ok(mut body) = serde_json::from_str::<Body>(&text) else {
            continue;
        };
        let mut changed = false;
        let branches = body.test.iter_mut().flat_map(|t| t.branches.iter_mut());
        for link in std::iter::once(&mut body.link)
            .chain(body.chain.iter_mut())
            .chain(branches.flatten())
        {
            if let LinkAction::SendWebhook { webhook } = &mut link.action
                && webhook.eq_ignore_ascii_case(old)
            {
                *webhook = new.to_string();
                changed = true;
            }
        }
        if changed {
            tx.execute(
                "UPDATE workflow_firing SET body_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&body)?, id],
            )?;
        }
    }
    Ok(())
}

/// As [`rename_webhook`], also for the firings whose test may still be going:
/// their branches can hold another test.
pub(crate) fn rename_test(
    tx: &Transaction<'_>,
    project_id: i64,
    old: &str,
    new: &str,
) -> Result<(), StoreError> {
    let open: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, body_json FROM workflow_firing
             WHERE project_id = ?1 AND (state IN ('pending', 'waiting')
                 OR (state = 'fired' AND CASE WHEN json_valid(body_json)
                     THEN json_extract(body_json, '$.test') END IS NOT NULL))",
        )?;
        stmt.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    for (id, text) in open {
        let Ok(mut body) = serde_json::from_str::<Body>(&text) else {
            continue;
        };
        let branches = body.test.iter_mut().flat_map(|t| t.branches.iter_mut());
        let mut changed = false;
        for link in std::iter::once(&mut body.link)
            .chain(body.chain.iter_mut())
            .chain(branches.flatten())
        {
            if let LinkAction::RunTest { definition } = &mut link.action
                && definition.eq_ignore_ascii_case(old)
            {
                *definition = new.to_string();
                changed = true;
            }
        }
        if changed {
            tx.execute(
                "UPDATE workflow_firing SET body_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&body)?, id],
            )?;
        }
    }
    Ok(())
}

struct Due {
    id: i64,
    workflow_id: i64,
    /// The version `body` was taken from.
    version: i64,
    link_key: String,
    project_id: i64,
    project: String,
    /// 0 for a firing on a completed initiative: its card does not exist
    /// until the firing makes it, and no card has that id.
    issue_id: i64,
    /// The completed initiative a card-less firing is about.
    initiative: Option<i64>,
    event_id: i64,
    column_id: i64,
    assignee: Option<i64>,
    body: String,
    /// When its settle time ends.
    due: i64,
}

/// Why a due firing did not act.
enum No {
    /// The board or the workflow moved on.
    Stale(String),
    Refused(String),
    /// What the block names is gone or no longer allowed.
    Broken(String),
    /// A round limit or a budget: a person decides what happens next.
    Limit(Box<Decision>),
    /// A creation cap: refused.
    Capped(Box<Decision>),
    /// The link needs a person's confirmation first.
    Ask,

    /// The plan has to be checked first: the firing stays pending.
    Check(Box<workflow_check::Needed>),
    /// A rule's chain limit: refused without a comment, as for a rule.
    Quiet(String),
    /// A rule's limit per minute: as quiet, and noted in the event log.
    RateLimited(i64),
}

/// What a firing wrote.
enum Done {
    Started(Box<runs::Created>),
    /// A card made for a completed initiative, and the run started on it.
    Seeded {
        run: Box<runs::Created>,
        issue: i64,
    },
    Board {
        created_issue: Option<i64>,
        /// The run of a `start_agent` block.
        run: Option<Box<runs::Created>>,
    },
    /// A move refused because a person has to confirm the card: the card is
    /// marked ready for them, and that is kept.
    AskedPerson(String),
    /// A start of this batching node: the firing joins its waiting items.
    Collect(String),
}

const DUE: &str = "SELECT f.id, f.workflow_id, f.link_key, f.project_id, p.key,
        COALESCE(f.issue_id, 0), f.latest_event_id, COALESCE(f.column_id, 0), f.assignee_id,
        f.body_json, f.workflow_version, f.initiative_id, f.due
    FROM workflow_firing f JOIN project p ON p.id = f.project_id";

fn due_row(r: &Row<'_>) -> rusqlite::Result<Due> {
    Ok(Due {
        id: r.get(0)?,
        workflow_id: r.get(1)?,
        link_key: r.get(2)?,
        project_id: r.get(3)?,
        project: r.get(4)?,
        issue_id: r.get(5)?,
        event_id: r.get(6)?,
        column_id: r.get(7)?,
        assignee: r.get(8)?,
        body: r.get(9)?,
        version: r.get(10)?,
        initiative: r.get(11)?,
        due: r.get(12)?,
    })
}

fn load_due(conn: &Connection, firing: i64) -> Result<Due, StoreError> {
    Ok(conn.query_row(&format!("{DUE} WHERE f.id = ?1"), [firing], due_row)?)
}

/// The oldest due firing that may act now; with `rules_only`, among those of
/// workflows which act as a rule.
fn next_due(
    tx: &Transaction<'_>,
    now: i64,
    agent_steps: bool,
    rules_only: bool,
) -> Result<Option<Due>, StoreError> {
    let mut found = None;
    {
        let mut stmt = tx.prepare(&format!(
            "{DUE}
                 WHERE f.state = 'pending' AND f.due <= ?1
                   AND (?2 OR {BLOCK_FIRING})
                   AND (NOT ?3 OR EXISTS (SELECT 1 FROM workflow w
                       WHERE w.id = f.workflow_id AND w.from_rule_version = w.version))
                   AND NOT EXISTS (SELECT 1 FROM workflow_batch_item b WHERE b.firing_id = f.id)
                   AND NOT EXISTS (SELECT 1 FROM workflow w
                       WHERE w.id = f.workflow_id AND w.validating_run IS NOT NULL)
                   -- Triage, removal review and planning of a card with an active run wait
                   -- for it to end: a card has one active run at a time, and a
                   -- change made while it was going is triaged too.
                   AND NOT (CASE WHEN json_valid(f.body_json) THEN EXISTS (
                           SELECT 1 FROM json_each(f.body_json, '$.node.rights') j
                           WHERE j.value IN ('triage', 'removal_review', 'plan_ideas'))
                       ELSE 0 END
                       AND EXISTS (SELECT 1 FROM run r WHERE r.issue_id = f.issue_id
                           AND r.status IN ('queued', 'starting', 'running')
                           AND r.question_id IS NULL))
                 ORDER BY f.due, f.id"
        ))?;
        let mut rows = stmt.query(params![now, agent_steps, rules_only])?;
        while let Some(row) = rows.next()? {
            let due = due_row(row)?;
            // The firings of a paused workflow wait.
            if !waits_for_team(tx, &due)?
                && gate::ask(tx, &WorkflowPause, due.project_id, due.id)?.allowed()
            {
                found = Some(due);
                break;
            }
        }
    }
    Ok(found)
}

/// Whether the firing is to start the card's team and there is none to start.
/// Once the card has moved on, or the workflow is off, it is due as any other,
/// to end as stale.
fn waits_for_team(conn: &Connection, due: &Due) -> Result<bool, StoreError> {
    if !serde_json::from_str::<Body>(&due.body).is_ok_and(|b| b.starts_card_team()) {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM issue i JOIN workflow w ON w.id = ?2 AND w.enabled = 1
         WHERE i.id = ?1 AND i.assignee_id IS NULL AND i.archived = 0 AND i.column_id = ?3)",
        params![due.issue_id, due.workflow_id, due.column_id],
        |r| r.get(0),
    )?)
}

/// The agent of the team which has the card, or why there is none to start.
fn card_team(conn: &Connection, issue_id: i64) -> Result<Result<i64, String>, StoreError> {
    let holder: Option<(i64, String, Option<i64>)> = conn
        .query_row(
            "SELECT u.id, u.name, a.id FROM issue i JOIN user u ON u.id = i.assignee_id
             LEFT JOIN agent a ON a.user_id = u.id WHERE i.id = ?1",
            [issue_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match holder {
        None => Err("the card has no team".to_string()),
        Some((_, _, Some(agent))) => Ok(agent),
        Some((user, name, None)) if crate::teams::is_human_team(conn, user)? => {
            Err(crate::teams::no_run_note(&name))
        }
        Some((_, name, None)) => Err(format!("{name}, who has the card, is not a team")),
    })
}

/// Whether the agent has a run on the card that is still going: giving a card to
/// a team starts one by itself, unless the team's settings say otherwise.
fn at_work(conn: &Connection, issue_id: i64, agent_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
         AND status IN ('queued', 'starting', 'running') AND question_id IS NULL)",
        [issue_id, agent_id],
        |r| r.get(0),
    )?)
}

/// Decides one due firing.
fn fire(
    tx: &Transaction<'_>,
    now: i64,
    settings: Settings,
    starter: &dyn NodeStarter,
    due: Due,
) -> Result<Step, StoreError> {
    let before = events::latest_event_id(tx)?;
    tx.execute_batch("SAVEPOINT workflow_fire")?;
    let mut decision = if due.initiative.is_some() {
        act_completed(tx, now, starter, &due, settings.rule_limits)
    } else {
        act(tx, now, starter, &due, settings.rule_limits)
    };
    // Whatever did not act leaves nothing behind but the record.
    if !matches!(decision, Ok(Ok(_))) {
        tx.execute_batch("ROLLBACK TO workflow_fire")?;
    }
    tx.execute_batch("RELEASE workflow_fire")?;
    if let Ok(Ok(Done::Collect(node))) = &decision {
        batch::collect(tx, now, &due, node)?;
        return Ok(Step {
            more: true,
            started: Vec::new(),
        });
    }
    if let Ok(Err(No::Check(needed))) = &decision {
        let number: i64 = tx.query_row(
            "SELECT number FROM issue WHERE id = ?1",
            [due.issue_id],
            |r| r.get(0),
        )?;
        tx.execute_batch("SAVEPOINT workflow_check")?;
        match workflow_check::start(tx, now, starter, &due.project, number, needed) {
            Ok(created) => {
                tx.execute_batch("RELEASE workflow_check")?;
                return Ok(Step {
                    more: true,
                    started: vec![created],
                });
            }
            // A check that cannot start refuses the link: no work goes out.
            Err(err) => {
                tx.execute_batch("ROLLBACK TO workflow_check")?;
                tx.execute_batch("RELEASE workflow_check")?;
                decision = Err(err);
            }
        }
    }
    let mut started = None;
    let mut created_issue = None;
    // The confirmation refusal brings its own comment.
    let mut told = false;
    // What a gate said, to be written once the firing is decided.
    let mut gated = None;
    let mut rate_limited = None;
    // Refused for what a rule would count as failed, not refused.
    let broken = match &decision {
        Ok(Err(No::Broken(_))) => true,
        Err(StoreError::Rejected(why)) => {
            !matches!(why, Rejection::Conflict(_) | Rejection::Forbidden(_))
        }
        _ => false,
    };
    let mut gate_says = |decision: Box<Decision>| {
        let why = decision.reason().unwrap_or_default();
        gated = Some(decision);
        why
    };
    let (state, reason) = match decision {
        Ok(Ok(Done::Started(created))) => {
            started = Some(*created);
            ("fired", String::new())
        }
        Ok(Ok(Done::Seeded { run, issue })) => {
            started = Some(*run);
            created_issue = Some(issue);
            ("fired", String::new())
        }
        Ok(Ok(Done::Board {
            created_issue: made,
            run,
        })) => {
            created_issue = made;
            started = run.map(|run| *run);
            ("fired", String::new())
        }
        Ok(Ok(Done::AskedPerson(why))) => {
            told = true;
            ("refused", why)
        }
        Ok(Err(No::Stale(why))) => ("skipped_stale", why),
        Ok(Err(No::Refused(why) | No::Broken(why))) => ("refused", why),
        Ok(Err(No::Quiet(why))) => {
            told = true;
            ("refused", why)
        }
        Ok(Err(No::RateLimited(per_minute))) => {
            told = true;
            rate_limited = Some(per_minute);
            (
                "refused",
                format!("rate limit: {per_minute} firings in the last minute"),
            )
        }
        Ok(Err(No::Limit(decision))) => ("stopped_limit", gate_says(decision)),
        Ok(Err(No::Capped(decision))) => ("refused", gate_says(decision)),
        Ok(Err(No::Ask)) => ("waiting", String::new()),
        // Handled above: it either started the check or became an error.
        Ok(Err(No::Check(_))) => ("failed", "the plan was not checked".to_string()),
        // Handled above too.
        Ok(Ok(Done::Collect(_))) => ("failed", "the item was not collected".to_string()),
        Err(StoreError::Rejected(Rejection::Conflict(why) | Rejection::Forbidden(why))) => {
            ("refused", why)
        }
        Err(StoreError::Rejected(why)) => ("refused", why.to_string()),
        Err(err) => ("failed", err.to_string()),
    };
    // What a rule's firing log calls it; a stale or waiting firing is not in it.
    let rule_outcome = match state {
        "fired" => Some("fired"),
        "failed" => Some("failed"),
        "refused" if broken => Some("failed"),
        "refused" | "stopped_limit" => Some("refused"),
        _ => None,
    };
    let run_id = started.as_ref().map(|c| c.run.id);
    let decided = (state != "waiting").then_some(now);
    tx.execute(
        "UPDATE workflow_firing SET state = ?1, reason = ?2, run_id = ?3, decided = ?4
         WHERE id = ?5",
        params![state, reason, run_id, decided, due.id],
    )?;
    if state == "waiting" {
        // One question per link and card: the newest.
        tx.execute(
            "UPDATE workflow_firing
             SET state = 'skipped_stale', reason = 'a newer event asks again', decided = ?1
             WHERE workflow_id = ?2 AND link_key = ?3 AND COALESCE(issue_id, 0) = ?4
               AND initiative_id IS ?6 AND state = 'waiting' AND id <> ?5",
            params![
                now,
                due.workflow_id,
                due.link_key,
                due.issue_id,
                due.id,
                due.initiative
            ],
        )?;
        crate::notifications::add_for_firing(tx, now, due.id, "confirmation")?;
    }
    if state == "stopped_limit" {
        raise_marker(tx, now, &due, &reason)?;
    }
    if let Some(issue) = created_issue {
        tx.execute(
            "UPDATE workflow_firing SET body_json = json_set(body_json, '$.created_issue', ?1)
             WHERE id = ?2",
            params![issue, due.id],
        )?;
    }
    // An unreadable body is already `failed`; failing here would retry it for ever.
    let board = serde_json::from_str::<Body>(&due.body)
        .is_ok_and(|b| b.link.action != LinkAction::StartNode);
    if state == "fired" && due.initiative.is_none() {
        follow_on(tx, now, &due)?;
        // A test queued before for this revision may have ended already.
        follow_test(tx, now, due.id)?;
    }
    // A firing on a completed initiative has no card to comment on: the
    // activity list and the marker tell.
    if due.initiative.is_none()
        && (state == "stopped_limit"
            || (state == "refused" && board && !told && !acts_as_rule(tx, due.workflow_id)?))
    {
        report(tx, now, &due, state, &reason)?;
    }
    if let Some(outcome) = rule_outcome {
        log_as_rule(tx, now, &due, outcome, &reason, rate_limited)?;
    }
    tx.execute(
        "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
         SELECT 0, '', id, ?1 FROM event WHERE id > ?2",
        params![due.id, before],
    )?;
    // After the firing's own writes are listed: the decision is about the
    // firing, not something it did.
    if let Some(decision) = &gated {
        gates::record(tx, now, None, decision, Some(due.event_id))?;
    }
    if let Some(per_minute) = rate_limited {
        warn_rate(tx, now, &due, per_minute)?;
    }
    let kind = match state {
        "fired" => "workflow.fired",
        "skipped_stale" => "workflow.skipped",
        "waiting" => "workflow.waiting",
        _ => "workflow.refused",
    };
    emit_as(
        tx,
        now,
        None,
        Some(due.project_id),
        "workflow",
        due.workflow_id,
        kind,
        &json!({
            "firing_id": due.id,
            "link": due.link_key,
            "event_id": due.event_id,
            "state": state,
            "reason": reason,
            "run_id": run_id,
        }),
    )?;
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidFire);
    Ok(Step {
        more: true,
        started: started.into_iter().collect(),
    })
}

/// Adds what a workflow that stands for a rule did to the rule's firing log.
fn log_as_rule(
    tx: &Transaction<'_>,
    now: i64,
    due: &Due,
    outcome: &str,
    reason: &str,
    rate_limited: Option<i64>,
) -> Result<(), StoreError> {
    let Some((project_id, rule)) = workflows::rule_view::standing_for(tx, due.workflow_id)? else {
        return Ok(());
    };
    if let Some(per_minute) = rate_limited {
        automations::warn_rate(tx, now, project_id, &rule, per_minute)?;
    }
    // The rule itself may have logged this event before the workflow took over.
    let logged: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM automation_firing WHERE rule_id = ?1 AND event_id = ?2)",
        params![rule.id, due.event_id],
        |r| r.get(0),
    )?;
    if logged {
        return Ok(());
    }
    let as_rule = acts_as_rule(tx, due.workflow_id)?;
    let chain = serde_json::from_str::<Body>(&due.body).map_or(0, |b| {
        if as_rule {
            b.origin.direct.len()
        } else {
            b.origin.path.len()
        }
    });
    let actions = if outcome == "fired" {
        &rule.actions[..]
    } else {
        &[]
    };
    automations::write_firing(
        tx,
        now,
        project_id,
        &rule,
        due.event_id,
        i64::try_from(chain).unwrap_or(i64::MAX).saturating_add(1),
        outcome,
        reason,
        actions,
    )
}

/// Writes `workflow.rate_limited`, at most once a minute per workflow.
fn warn_rate(tx: &Transaction<'_>, now: i64, due: &Due, per_minute: i64) -> Result<(), StoreError> {
    let recently: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM event WHERE kind = 'workflow.rate_limited'
                        AND entity_id = ?1 AND time > ?2)",
        params![due.workflow_id, now.saturating_sub(MINUTE_MILLIS)],
        |r| r.get(0),
    )?;
    if recently {
        return Ok(());
    }
    let name: String = tx.query_row(
        "SELECT workflow_name FROM workflow_firing WHERE id = ?1",
        [due.id],
        |r| r.get(0),
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(due.project_id),
        "workflow",
        due.workflow_id,
        "workflow.rate_limited",
        &json!({ "name": name, "link": due.link_key, "per_minute": per_minute }),
    )
}

/// [`Workflow::unbudgeted`] by id.
fn acts_as_rule(conn: &Connection, workflow_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow WHERE id = ?1 AND from_rule_version = version)",
        [workflow_id],
        |r| r.get(0),
    )?)
}

/// After a block's firing acted: records the firing of the first block after it
/// that waits or asks, if there is one, about the card as it is now.
fn follow_on(tx: &Transaction<'_>, now: i64, due: &Due) -> Result<(), StoreError> {
    let Ok(body) = serde_json::from_str::<Body>(&due.body) else {
        return Ok(());
    };
    let mut rest = body.chain.iter().skip_while(|l| l.joined());
    let Some(next) = rest.next() else {
        return Ok(());
    };
    let rest: Vec<Link> = rest.cloned().collect();
    let Some(workflow) = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
    else {
        return Ok(());
    };
    let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
    let (Some(event), Some(card), Some(way)) = (
        found.first(),
        card(tx, due.issue_id)?,
        way_through(tx, "id = ?1", [due.id])?,
    ) else {
        return Ok(());
    };
    let at = Target::Follower(due.issue_id, &card, &way, &rest, body.tested);
    record(tx, now, due.project_id, &workflow, next, event, at)
}

/// Records the branch of every firing that waits for the run `run_id`.
fn follow_finished_test(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    run_id: i64,
) -> Result<(), StoreError> {
    // Newest first: a branch is recorded once, with the card as last seen.
    let waiting: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM workflow_firing
             WHERE project_id = ?1 AND state = 'fired'
               AND CASE WHEN json_valid(body_json)
                   THEN json_extract(body_json, '$.test.run_id') END = ?2
             ORDER BY id DESC",
        )?;
        stmt.query_map([project_id, run_id], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    for firing in waiting {
        follow_test(tx, now, firing)?;
    }
    Ok(())
}

/// Records the block that follows the end of the test a firing queued, when
/// that test has ended. Repeating it records nothing more.
fn follow_test(tx: &Transaction<'_>, now: i64, firing: i64) -> Result<(), StoreError> {
    let due = load_due(tx, firing)?;
    let Ok(Body {
        test: Some(test), ..
    }) = serde_json::from_str::<Body>(&due.body)
    else {
        return Ok(());
    };
    let run = validation_runs::by_id(tx, due.project_id, test.run_id)?;
    let branch = match run.state {
        validation_runs::State::Queued | validation_runs::State::Running => return Ok(()),
        validation_runs::State::Passed => Branch::Pass,
        validation_runs::State::Failed | validation_runs::State::Inconclusive => Branch::Fail,
    };
    let Some(chain) = test
        .branches
        .iter()
        .find(|chain| chain.first().is_some_and(|l| l.branch == Some(branch)))
    else {
        return Ok(());
    };
    let Some(workflow) = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
    else {
        return Ok(());
    };
    // Turned off and on again while the test ran: history is not replayed.
    let since: i64 = tx.query_row(
        "SELECT since_event FROM workflow WHERE id = ?1",
        [workflow.id],
        |r| r.get(0),
    )?;
    if due.event_id <= since {
        return Ok(());
    }
    let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
    let (Some(event), Some(now_is), Some(way)) = (
        found.first().filter(|e| e.id == due.event_id),
        card(tx, due.issue_id)?,
        way_through(tx, "id = ?1", [firing])?,
    ) else {
        return Ok(());
    };
    let seen = Card {
        number: now_is.number,
        column_id: test.column_id,
        assignee: test.assignee,
        archived: false,
    };
    let at = Target::Follower(
        due.issue_id,
        &seen,
        &way,
        &chain[1..],
        Some(run.revision_id),
    );
    record(tx, now, due.project_id, &workflow, &chain[0], event, at)
}

/// Queues the run of a test block and notes on the firing what follows it.
fn queue_test(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    due: &Due,
    definition: &str,
    event: &Event,
    on_card: Option<(i64, i64)>,
) -> Result<Result<(), No>, StoreError> {
    let refused = |why: &str| Ok(Err(No::Refused(why.to_string())));
    let Some((issue_id, _)) = on_card else {
        return refused("there is no card to test");
    };
    let repository: bool = tx.query_row(
        "SELECT repo_path IS NOT NULL FROM project WHERE id = ?1",
        [due.project_id],
        |r| r.get(0),
    )?;
    if !repository {
        return refused("the project has no repository to take the revision from");
    }
    // The revision the event is about, when it is one of this card's.
    let named: Option<i64> = match event.payload["revision_id"].as_i64() {
        Some(revision) if event.kind == "change.revision_added" => tx
            .query_row(
                "SELECT v.id FROM change_revision v JOIN change c ON c.id = v.change_id
                 WHERE v.id = ?1 AND c.issue_id = ?2",
                [revision, issue_id],
                |r| r.get(0),
            )
            .optional()?,
        _ => None,
    };
    let revision = match named {
        Some(revision) => Some(revision),
        None => validation_triggers::newest_revision(tx, issue_id)?,
    };
    let Some(revision) = revision else {
        return refused("the card has no revision to test");
    };
    let definition = test_definitions::get_by_name(tx, &due.project, definition)?;
    let run = validation_triggers::queue_for_workflow(
        tx,
        now,
        actor,
        due.project_id,
        definition.id,
        revision,
    )?;
    let Some(card) = card(tx, issue_id)? else {
        return refused("the card is gone");
    };
    let branches = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
        .map(|w| w.definition.branches(&due.link_key))
        .unwrap_or_default();
    Ok(Ok(note_test(
        tx,
        due.id,
        &Test {
            run_id: run,
            branches,
            column_id: card.column_id,
            assignee: card.assignee,
        },
    )?))
}

fn note_test(tx: &Transaction<'_>, firing: i64, test: &Test) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workflow_firing SET body_json = json_set(body_json, '$.test', json(?1))
         WHERE id = ?2",
        params![serde_json::to_string(test)?, firing],
    )?;
    Ok(())
}

/// The run whose end `event` tells of: a run's own event, or the mark of a
/// batch item (the only workflow event a firing can come from).
fn ended_run(event: &Event) -> Option<i64> {
    match event.entity_kind.as_str() {
        "run" => Some(event.entity_id),
        "workflow" => event.payload["run_id"].as_i64(),
        _ => None,
    }
}

/// The card is in a completed or canceled column and its last move was by a
/// person, in an event newer than `after`.
fn closed_by_a_person(conn: &Connection, issue_id: i64, after: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.id = ?1 AND c.state_type IN ('completed', 'canceled')
               AND (SELECT u.kind = 'human' AND e.id > ?2
                    FROM event e JOIN user u ON u.id = e.actor_id
                    WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                      AND e.kind = 'issue.moved'
                    ORDER BY e.id DESC LIMIT 1))",
        params![issue_id, after],
        |r| r.get(0),
    )?)
}

fn act(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    due: &Due,
    rules: automations::Limits,
) -> Result<Result<Done, No>, StoreError> {
    let stale = |why: &str| Ok(Err(No::Stale(why.to_string())));
    let refused = |why: String| Ok(Err(No::Refused(why)));
    let body: Body = serde_json::from_str(&due.body)?;
    let Some(workflow) = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
    else {
        return stale("the workflow is off or was deleted");
    };
    let Some(card) = card(tx, due.issue_id)? else {
        return stale("the card is gone");
    };
    if held(tx, due.issue_id, &workflow)? {
        return stale("the card is held");
    }
    // A rule acts on what matched, whatever the board says by now.
    if workflow.unbudgeted() && body.link.is_block() {
        let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
        let Some(event) = found.first().filter(|e| e.id == due.event_id) else {
            return stale("the event is no longer kept");
        };
        let number = Some(card.number);
        return act_block(
            tx, now, starter, due, &workflow, &body, event, number, rules,
        );
    }
    if card.archived {
        return stale("the card was archived");
    }
    if card.column_id != due.column_id {
        return stale("the card was moved or closed");
    }
    // Whoever has the card now is the one to start.
    if card.assignee != due.assignee && !body.starts_card_team() {
        return stale("the card was reassigned");
    }
    // A pass must not be taken for work that was never tested.
    if let Some(tested) = body.tested
        && validation_triggers::newest_revision(tx, due.issue_id)? != Some(tested)
    {
        return stale("the card has a newer revision than the one tested");
    }
    let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
    let Some(event) = found.first().filter(|e| e.id == due.event_id) else {
        return stale("the event is no longer kept");
    };
    if event.kind == "issue.removal_requested" && crate::removal::open(tx, due.issue_id)?.is_none()
    {
        return stale("the removal request was decided");
    }
    if !crate::automations::condition_holds(tx, &body.link.condition, event)? {
        return stale("the link's condition no longer holds");
    }
    // The card may have been closed before the engine read the event (after a
    // restart, say), and a card closed while a run was still going is unchanged
    // since the run ended: the comparison above sees neither.
    let ended = ended_run(event);
    let closed_after = if ended.is_some() { 0 } else { event.id };
    if closed_by_a_person(tx, due.issue_id, closed_after)? {
        return stale("a person closed the card");
    }
    if let Some(run) = ended {
        let newer: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND id > ?2
                            AND workflow_link IS NOT '' AND question_id IS NULL)",
            params![due.issue_id, run],
            |r| r.get(0),
        )?;
        if newer {
            return stale("a newer run exists on the card");
        }
    }
    let planning = idea_planner::is_trigger(&body.link.on);
    if planning && !idea_planner::waiting(tx, due.issue_id)? {
        return stale("the idea no longer waits for its planner");
    }
    if body.link.is_block() {
        let number = Some(card.number);
        return act_block(
            tx, now, starter, due, &workflow, &body, event, number, rules,
        );
    }
    let Some(node) = &body.node else {
        return refused("the link names no node to act as".into());
    };
    let starts_run = matches!(
        body.link.action,
        LinkAction::StartNode | LinkAction::Delegate
    );
    let batches = batch::setting(&workflow, &node.key).is_some();
    if batches && body.link.action == LinkAction::Delegate {
        return refused("a batching node takes work from start_node links only".into());
    }
    if let Some(problem) = workflows::problems_now(tx, &workflow)?.first() {
        return refused(format!("{}: {}", problem.path, problem.message));
    }
    // The scope holds for starting a run too: the run could not see its card.
    let creates = matches!(body.link.action, LinkAction::CreateCard { .. });
    let current = workflow.definition.nodes.iter();
    for held in std::iter::once(node).chain(current.filter(|n| n.key == node.key)) {
        let narrow = !held.scope.cards.is_empty() || !held.scope.labels.is_empty();
        if (creates && narrow)
            || !workflow_limits::node_covers(
                tx,
                &held.scope,
                &due.project,
                &due.project,
                card.number,
            )?
        {
            return refused(format!(
                "{} is outside the scope of node \"{}\"",
                if creates && narrow {
                    "a new card"
                } else {
                    "the card"
                },
                node.key
            ));
        }
    }
    if let Some(right) = right_needed(&body.link.action) {
        // The node as it was at the event and as it is now: a right taken away
        // in between is gone, and one added in between does not count yet.
        let holds = |n: &Node| n.rights.iter().any(|r| r == right);
        let current = workflow.definition.nodes.iter();
        if !holds(node) || !current.filter(|n| n.key == node.key).any(holds) {
            return refused(format!(
                "node \"{}\" does not have the right \"{right}\"",
                node.key
            ));
        }
    }
    let agent: Option<(i64, i64, bool)> = tx
        .query_row(
            "SELECT a.id, u.id, a.enabled = 1 AND u.disabled = 0
             FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [&node.agent],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((agent_id, agent_user, agent_on)) = agent else {
        return refused(format!("unknown agent {:?}", node.agent));
    };
    // A comment or a new card that mentions an agent starts a run too.
    let wakes_agent = wakes_agent(tx, &workflow.definition.name, &body.link, event)?;
    let limits = gate::ask(tx, &WorkflowLimit::at(now), due.project_id, due.id)?;
    if !limits.allowed() {
        return Ok(Err(No::Limit(Box::new(limits))));
    }
    // Last of the checks: nobody is asked about what would not happen anyway.
    if body.link.requires_confirmation && body.confirmed_by.is_none() {
        return Ok(Err(No::Ask));
    }
    // The batch's start asks for the plan check and starts the run.
    if batches && body.link.action == LinkAction::StartNode {
        return Ok(Ok(Done::Collect(node.key.clone())));
    }
    // No work goes out on a plan nobody validated.
    if (starts_run || wakes_agent)
        && let Some(needed) = workflow_check::needed(tx, due.project_id, &workflow)?
    {
        return Ok(Err(No::Check(Box::new(needed))));
    }
    if body.link.action != LinkAction::StartNode {
        // The runner checks this itself when it starts a run.
        if !agent_on {
            return refused(format!("agent {} is disabled", node.agent));
        }
        let actor = Principal {
            user_id: agent_user,
            role: Role::Agent,
            scope: Scope::Write,
        };
        // What the workflow does to its own plan asks for no new check.
        let own = workflow_plan::before_own_write(tx, workflow.id)?;
        let before = events::latest_event_id(tx)?;
        let done = board_action(
            tx,
            now,
            &BoardAction {
                actor,
                workflow: &workflow,
                node: Some(node),
                link: &body.link,
                due,
                card: Some((due.issue_id, card.number)),
                event,
            },
        )?;
        if matches!(done, Ok(Done::Board { .. }))
            && let Some(over) = over_budget(tx, now, due, runs_asked(tx, before)?)?
        {
            return Ok(Err(over));
        }
        if let Some(own) = own {
            workflow_plan::keep(tx, &own)?;
        }
        return Ok(done);
    }
    let round = round_of(workflow.id, &body.origin);
    let validated = workflow_plan::validated(tx, workflow.id)?.map(|v| v.version);
    // A planner keeps one context per idea and is told about the idea.
    let (context, brief) = if planning {
        (
            Some(idea_planner::context_name(tx, due.issue_id)?),
            Some(idea_planner::brief(tx, due.issue_id)?),
        )
    } else {
        (node.context.clone(), None)
    };
    let created = starter.start_node(
        tx,
        now,
        &StartNode {
            agent_id,
            project: &due.project,
            number: card.number,
            trigger_event_id: Some(due.event_id),
            actor: event.actor,
            context_name: context.as_deref(),
            question: None,
            mark: Mark {
                workflow_id: workflow.id,
                version: due.version,
                node: Some(&node.key),
                link: &due.link_key,
                round,
                message: &node.message,
                plan_version: validated.as_deref(),
                batch: brief.as_deref(),
            },
        },
    )?;
    if created.duplicate {
        return refused(format!(
            "this event already started a run of agent {}",
            node.agent
        ));
    }
    if node.rights.iter().any(|r| r == "triage") {
        crate::triage::handled(tx, due.issue_id)?;
    }
    if planning {
        idea_planner::run_starting(tx, due.issue_id)?;
    }
    Ok(Ok(Done::Started(Box::new(created))))
}

/// A firing on a completed initiative: makes the card in the initiative and
/// starts the link's `to` node on it, in the firing's transaction. The checks
/// are those of a card firing that creates a card and starts a run.
fn act_completed(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    due: &Due,
    rules: automations::Limits,
) -> Result<Result<Done, No>, StoreError> {
    let stale = |why: &str| Ok(Err(No::Stale(why.to_string())));
    let refused = |why: String| Ok(Err(No::Refused(why)));
    let body: Body = serde_json::from_str(&due.body)?;
    let Some(workflow) = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
    else {
        return stale("the workflow is off or was deleted");
    };
    let Some(initiative) = due.initiative else {
        return refused("the firing names no initiative".into());
    };
    if workflow.unbudgeted() && body.link.is_block() {
        let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
        let Some(event) = found.first().filter(|e| e.id == due.event_id) else {
            return stale("the event is no longer kept");
        };
        return act_block(tx, now, starter, due, &workflow, &body, event, None, rules);
    }
    let complete: Option<bool> = tx
        .query_row(
            "SELECT completion_reported FROM initiative WHERE id = ?1",
            [initiative],
            |r| r.get(0),
        )
        .optional()?;
    match complete {
        None => return stale("the initiative is gone"),
        Some(false) => return stale("the initiative is no longer complete"),
        Some(true) => {}
    }
    let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
    let Some(event) = found.first().filter(|e| e.id == due.event_id) else {
        return stale("the event is no longer kept");
    };
    if !crate::automations::condition_holds(tx, &body.link.condition, event)? {
        return stale("the link's condition no longer holds");
    }
    if body.link.is_block() {
        return act_block(tx, now, starter, due, &workflow, &body, event, None, rules);
    }
    let LinkAction::CreateCard {
        title,
        column_id,
        description,
        type_id,
        in_initiative,
    } = &body.link.action
    else {
        return refused("a link on a completed initiative can only create a card".into());
    };
    let Some(node) = &body.node else {
        return refused("the link names no node to start".into());
    };
    if batch::setting(&workflow, &node.key).is_some() {
        return refused("a batching node takes work from cards, not from an initiative".into());
    }
    if let Some(problem) = workflows::problems_now(tx, &workflow)?.first() {
        return refused(format!("{}: {}", problem.path, problem.message));
    }
    let current = workflow.definition.nodes.iter();
    for held in std::iter::once(node).chain(current.filter(|n| n.key == node.key)) {
        if !held.scope.cards.is_empty()
            || !held.scope.labels.is_empty()
            || !workflow_limits::node_covers(tx, &held.scope, &due.project, &due.project, 0)?
        {
            return refused(format!(
                "a new card is outside the scope of node \"{}\"",
                node.key
            ));
        }
    }
    let agent: Option<(i64, i64, bool)> = tx
        .query_row(
            "SELECT a.id, u.id, a.enabled = 1 AND u.disabled = 0
             FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [&node.agent],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((agent_id, agent_user, agent_on)) = agent else {
        return refused(format!("unknown agent {:?}", node.agent));
    };
    let limits = gate::ask(tx, &WorkflowLimit::at(now), due.project_id, due.id)?;
    if !limits.allowed() {
        return Ok(Err(No::Limit(Box::new(limits))));
    }
    let capped = gate::ask(tx, &CreationCap::at(now), due.project_id, due.id)?;
    if !capped.allowed() {
        return Ok(Err(No::Capped(Box::new(capped))));
    }
    // Last of the checks: nobody is asked about what would not happen anyway.
    if body.link.requires_confirmation && body.confirmed_by.is_none() {
        return Ok(Err(No::Ask));
    }
    // The plan check runs on a card, and this card is not made yet.
    if workflow_check::needed(tx, due.project_id, &workflow)?.is_some() {
        return refused("the plan of the workflow has not been checked".into());
    }
    if !agent_on {
        return refused(format!("agent {} is disabled", node.agent));
    }
    let actor = Principal {
        user_id: agent_user,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let name: String = tx.query_row(
        "SELECT name FROM initiative WHERE id = ?1",
        [initiative],
        |r| r.get(0),
    )?;
    let with_name = |text: &str| text.replace("{{initiative.name}}", &name);
    let made = issues::create_for_workflow(
        tx,
        now,
        &actor,
        &due.project,
        NewIssue {
            title: with_name(title),
            description: Some(with_name(description)),
            column_id: Some(*column_id),
            type_id: *type_id,
            initiative: in_initiative.then_some(initiative),
            ..NewIssue::default()
        },
    )?;
    let number = made.issue.number;
    let issue: i64 = tx.query_row(
        "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
        params![due.project_id, number],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE issue SET workflow_id = ?1, workflow_node = ?2 WHERE id = ?3",
        params![workflow.id, node.key, issue],
    )?;
    let validated = workflow_plan::validated(tx, workflow.id)?.map(|v| v.version);
    let run = starter.start_node(
        tx,
        now,
        &StartNode {
            agent_id,
            project: &due.project,
            number,
            trigger_event_id: Some(due.event_id),
            actor: event.actor,
            context_name: node.context.as_deref(),
            question: None,
            mark: Mark {
                workflow_id: workflow.id,
                version: due.version,
                node: Some(&node.key),
                link: &due.link_key,
                round: round_of(workflow.id, &body.origin),
                message: &node.message,
                plan_version: validated.as_deref(),
                batch: None,
            },
        },
    )?;
    if run.duplicate {
        return refused(format!(
            "this event already started a run of agent {}",
            node.agent
        ));
    }
    Ok(Ok(Done::Seeded {
        run: Box::new(run),
        issue,
    }))
}

/// A due action block: no node, so the automation user does it, under the same
/// limits, confirmation and plan check as a node's action. `number` is absent
/// for a completed initiative.
#[allow(clippy::too_many_arguments)]
fn act_block(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    due: &Due,
    workflow: &Workflow,
    body: &Body,
    event: &Event,
    number: Option<i64>,
    rules: automations::Limits,
) -> Result<Result<Done, No>, StoreError> {
    let refused = |why: &str| Ok(Err(No::Refused(why.to_string())));
    // A rule may name two agents; it is then refused, not broken.
    let starts = body
        .segment()
        .filter(|l| {
            matches!(
                l.action,
                LinkAction::StartAgent { .. } | LinkAction::AskTeam { .. }
            )
        })
        .count();
    if workflow.unbudgeted() && starts > 1 {
        return refused("a card has one active run: blocks applied together start one agent");
    }
    if let Some(problem) = workflows::problems_now(tx, workflow)?.first() {
        return Ok(Err(No::Broken(format!(
            "{}: {}",
            problem.path, problem.message
        ))));
    }
    if workflow.from_rule_version.is_some() {
        // The words a rule's firing log uses, while it acts as one.
        let (link, links) = if workflow.unbudgeted() {
            ("rule", "automations")
        } else {
            ("link", "links")
        };
        let chain = if workflow.unbudgeted() {
            let this = step_key(workflow.id, &due.link_key);
            if body.origin.direct.contains(&this) {
                return Ok(Err(No::Quiet(format!(
                    "loop: this event was caused by this {link}"
                ))));
            }
            &body.origin.direct
        } else {
            &body.origin.path
        };
        let depth = i64::try_from(chain.len()).unwrap_or(i64::MAX);
        if depth >= rules.max_depth {
            return Ok(Err(No::Quiet(format!(
                "loop: the chain of {links} is already {depth} deep, the limit"
            ))));
        }
        let since = now.saturating_sub(MINUTE_MILLIS);
        // A rule's own log, which also holds what it did before it was a
        // workflow.
        let as_rule: Option<i64> = tx
            .query_row(
                "SELECT rule_id FROM workflow_rule WHERE workflow_id = ?1",
                [workflow.id],
                |r| r.get(0),
            )
            .optional()?
            .filter(|_| workflow.unbudgeted());
        let recent: i64 = match as_rule {
            Some(rule_id) => tx.query_row(
                "SELECT COUNT(*) FROM automation_firing
                 WHERE rule_id = ?1 AND outcome = 'fired' AND time > ?2",
                params![rule_id, since],
                |r| r.get(0),
            )?,
            None => tx.query_row(
                "SELECT COUNT(*) FROM workflow_firing
                 WHERE workflow_id = ?1 AND link_key = ?2 AND state = 'fired' AND decided > ?3",
                params![workflow.id, due.link_key, since],
                |r| r.get(0),
            )?,
        };
        if recent >= rules.per_minute {
            return Ok(Err(No::RateLimited(rules.per_minute)));
        }
    }
    let unbounded =
        workflow.definition.budget == workflows::Budget::default() && !workflow.unbudgeted();
    // Placeholders can bring a mention in that the definition does not show.
    let mut wakes = false;
    for link in body.segment() {
        wakes |= wakes_agent(tx, &workflow.definition.name, link, event)?;
    }
    if wakes && unbounded {
        return refused("this would start a run, and the workflow has no budget");
    }
    let limits = gate::ask(tx, &WorkflowLimit::at(now), due.project_id, due.id)?;
    if !limits.allowed() {
        return Ok(Err(No::Limit(Box::new(limits))));
    }
    if body.link.requires_confirmation && body.confirmed_by.is_none() {
        return Ok(Err(No::Ask));
    }
    if wakes && let Some(needed) = workflow_check::needed(tx, due.project_id, workflow)? {
        // The plan check runs on a card, and there is none yet.
        if number.is_none() {
            return refused("the plan of the workflow has not been checked");
        }
        return Ok(Err(No::Check(Box::new(needed))));
    }
    let actor = crate::automations::actor_principal(tx, now)?;
    // What answers a limited run stays under its limits.
    let _under = crate::workflow_limits::answering(tx, event)?
        .map(|limits| UnderLimits::enter(Some(limits)));
    let behind = if workflow.unbudgeted() && body.link.is_block() {
        answered(tx, event)?
    } else {
        None
    };
    if let Some(behind) = behind {
        // Before the blocks: a run started for the event takes its mark from
        // this.
        follow(tx, behind, event.id, event.id)?;
        tx.execute(
            "UPDATE workflow_firing SET body_json = json_set(body_json, '$.behind', ?1)
             WHERE id = ?2",
            params![behind, due.id],
        )?;
    }
    let own = workflow_plan::before_own_write(tx, workflow.id)?;
    let alone = body.segment().nth(1).is_none();
    let before = events::latest_event_id(tx)?;
    let mut created = None;
    let mut cards = 0_i64;
    let mut start = None;
    let mut ask = None;
    // Always the last of the blocks applied together: what follows it waits.
    let mut test = None;
    // The card the blocks act on: the event's, or the one made for it.
    let mut on_card = number.map(|number| (due.issue_id, number));
    // Anything but done returns at once: the caller rolls all of it back.
    for link in body.segment() {
        if let LinkAction::StartAgent {
            agent,
            context,
            message,
        } = &link.action
        {
            start = Some((agent, context, message, on_card));
            continue;
        }
        if let LinkAction::RunTest { definition } = &link.action {
            test = Some(definition);
            continue;
        }
        if let LinkAction::AskTeam { agent, question } = &link.action {
            ask = Some((agent, question, on_card));
            continue;
        }
        let done = board_action(
            tx,
            now,
            &BoardAction {
                actor,
                workflow,
                node: None,
                link,
                due,
                card: on_card,
                event,
            },
        )?;
        match done {
            Ok(Done::Board { created_issue, .. }) => {
                if let Some(id) = created_issue {
                    if due.initiative.is_some() {
                        let number =
                            tx.query_row("SELECT number FROM issue WHERE id = ?1", [id], |r| {
                                r.get(0)
                            })?;
                        on_card = Some((id, number));
                    }
                    created = Some(id);
                    cards += 1;
                    // Written at once, so that the cap counts it for the next.
                    tx.execute(
                        "UPDATE workflow_firing
                         SET body_json = json_set(body_json, '$.created_issue', ?1, '$.cards', ?2)
                         WHERE id = ?3",
                        params![id, cards, due.id],
                    )?;
                }
            }
            // The mark for a person may stay only when nothing else was due.
            Ok(Done::AskedPerson(why)) if !alone => {
                return Ok(Err(No::Refused(format!("block \"{}\": {why}", link.key))));
            }
            other => return Ok(other),
        }
    }
    let mut starting = None;
    if let Some((agent, context, message, Some((issue_id, number)))) = start {
        let agent_id = if agent == CARD_TEAM {
            match card_team(tx, issue_id)? {
                Ok(id) => (!at_work(tx, issue_id, id)?).then_some(id),
                Err(why) => return refused(&why),
            }
        } else {
            let found: Option<i64> = tx
                .query_row(
                    "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
                     WHERE u.name = ?1 COLLATE NOCASE",
                    [agent],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = found else {
                return refused(&format!("unknown agent {agent:?}"));
            };
            Some(id)
        };
        starting = agent_id.map(|id| (id, context, message, number));
    }
    // Asked before the run of a `start_agent` block is made: from then on the
    // budget would count it twice.
    let asked =
        runs_asked(tx, before)?.saturating_add(i64::from(starting.is_some() || ask.is_some()));
    // A new card's title can bring a mention in that was not there to see.
    if asked > 0 && unbounded {
        return refused("this would start a run, and the workflow has no budget");
    }
    if let Some(over) = over_budget(tx, now, due, asked)? {
        return Ok(Err(over));
    }
    if let Some(own) = own {
        workflow_plan::keep(tx, &own)?;
    }
    if let Some(definition) = test
        && let Err(why) = queue_test(tx, now, &actor, due, definition, event, on_card)?
    {
        return Ok(Err(why));
    }
    let mut run = None;
    if let Some((agent_id, context, message, number)) = starting {
        let validated = workflow_plan::validated(tx, workflow.id)?.map(|v| v.version);
        // Inside `_under`: the run takes the limits of the run it answers.
        let made = starter.start_node(
            tx,
            now,
            &StartNode {
                agent_id,
                project: &due.project,
                number,
                trigger_event_id: Some(due.event_id),
                // A rule's run is the automation user's. Naming whoever caused
                // the event would, for one, bar them from approving it.
                actor: if workflow.unbudgeted() {
                    Some(actor.user_id)
                } else {
                    event.actor
                },
                context_name: context.as_deref(),
                question: None,
                mark: Mark {
                    workflow_id: workflow.id,
                    version: due.version,
                    node: None,
                    link: &due.link_key,
                    round: round_of(workflow.id, &body.origin),
                    message,
                    plan_version: validated.as_deref(),
                    batch: None,
                },
            },
        )?;
        if !made.duplicate {
            // The run stays that of the work it answers, under its limits.
            if behind.is_some() {
                inherit_mark(tx, made.run.id, event.id)?;
            }
            run = Some(Box::new(made));
        } else if !workflow.unbudgeted() {
            // To a rule, the run another one started for the event is its own.
            return refused("this event already started a run of that agent");
        }
    }
    if let Some((agent, question, Some((_, number)))) = ask {
        let found: Option<(i64, String)> = tx
            .query_row(
                "SELECT a.id, u.name FROM agent a JOIN user u ON u.id = a.user_id
                 WHERE u.name = ?1 COLLATE NOCASE",
                [agent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((agent_id, team)) = found else {
            return refused(&format!("unknown agent {agent:?}"));
        };
        let made_card = on_card.map(|(id, _)| id);
        let question =
            crate::automations::fill(tx, question, &workflow.definition.name, event, made_card)?;
        let comment = comments::add_question(
            tx,
            now,
            &actor,
            &due.project,
            number,
            &format!("Asking the {team} team for advice: {question}"),
            &team,
        )?;
        let validated = workflow_plan::validated(tx, workflow.id)?.map(|v| v.version);
        let made = starter.start_node(
            tx,
            now,
            &StartNode {
                agent_id,
                project: &due.project,
                number,
                trigger_event_id: Some(due.event_id),
                actor: event.actor,
                context_name: None,
                question: Some(comment),
                mark: Mark {
                    workflow_id: workflow.id,
                    version: due.version,
                    node: None,
                    link: &due.link_key,
                    round: round_of(workflow.id, &body.origin),
                    message: "",
                    plan_version: validated.as_deref(),
                    batch: None,
                },
            },
        )?;
        if made.duplicate {
            return refused("this event already started a run of that agent");
        }
        run = Some(Box::new(made));
    }
    Ok(Ok(Done::Board {
        created_issue: created,
        run,
    }))
}

/// Refuses a firing whose writes ask for `asked` runs when the budget does not
/// cover them all. How many they start is known only once they are made, so
/// the caller rolls them back.
fn over_budget(
    tx: &Transaction<'_>,
    now: i64,
    due: &Due,
    asked: i64,
) -> Result<Option<No>, StoreError> {
    if asked == 0 {
        return Ok(None);
    }
    let gate = WorkflowLimit::covering(now, asked);
    let limits = gate::ask(tx, &gate, due.project_id, due.id)?;
    Ok((!limits.allowed()).then(|| No::Limit(Box::new(limits))))
}

/// The description of a new card: as written, but for the initiative's name.
fn card_description(text: &str, event: &Event) -> String {
    match event.payload["title"].as_str() {
        Some(name) if event.entity_kind == "initiative" => {
            text.replace("{{initiative.name}}", name)
        }
        _ => text.to_string(),
    }
}

/// Whether doing a link's board action would mention or assign an agent, which
/// starts a run of it. An action block's text is taken with its placeholders
/// filled in.
fn wakes_agent(
    conn: &Connection,
    workflow_name: &str,
    link: &Link,
    event: &Event,
) -> Result<bool, StoreError> {
    let filled = |text: &str| -> Result<String, StoreError> {
        if link.is_block() {
            crate::automations::fill(conn, text, workflow_name, event, None)
        } else {
            Ok(text.to_string())
        }
    };
    match &link.action {
        LinkAction::StartAgent { .. } | LinkAction::AskTeam { .. } => Ok(true),
        LinkAction::Comment { text } => mentions_agent(conn, &filled(text)?),
        LinkAction::CreateCard { description, .. } => {
            mentions_agent(conn, &card_description(description, event))
        }
        LinkAction::Assign {
            assignee_id: Some(id),
        } => Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM agent WHERE user_id = ?1)",
            [id],
            |r| r.get(0),
        )?),
        _ => Ok(false),
    }
}

/// The node right a link's action needs. Starting a node's run is what the
/// workflow itself does, not something a node does to the board.
fn right_needed(action: &LinkAction) -> Option<&'static str> {
    match action {
        LinkAction::StartNode => None,
        LinkAction::Delegate => Some("delegate"),
        LinkAction::CreateCard { .. } => Some("create_cards"),
        LinkAction::Comment { .. } => Some("comment"),
        LinkAction::Move { .. } => Some("move"),
        // Only action blocks have these, and they have no node.
        LinkAction::Assign { .. }
        | LinkAction::AddLabel { .. }
        | LinkAction::RemoveLabel { .. }
        | LinkAction::SendWebhook { .. }
        | LinkAction::RunTest { .. }
        | LinkAction::RequireTests { .. }
        | LinkAction::RefuseMove { .. }
        | LinkAction::AskTeam { .. }
        | LinkAction::StartAgent { .. } => None,
    }
}

/// Whether a text mentions an agent, which starts a run of it.
pub fn mentions_agent(conn: &Connection, text: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare("SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    Ok(!comments::mention_ranges(text, &names).is_empty())
}

struct BoardAction<'a> {
    actor: Principal,
    workflow: &'a Workflow,
    /// Absent for an action block.
    node: Option<&'a Node>,
    link: &'a Link,
    due: &'a Due,
    /// The id and number of the card; absent for a completed initiative whose
    /// card is not made yet.
    card: Option<(i64, i64)>,
    /// The event which set the link off.
    event: &'a Event,
}

/// Any action but `start_node`, with the same functions and therefore the same
/// rules as an agent's own request.
fn board_action(
    tx: &Transaction<'_>,
    now: i64,
    action: &BoardAction<'_>,
) -> Result<Result<Done, No>, StoreError> {
    let BoardAction {
        actor,
        workflow,
        node,
        link,
        due,
        card,
        event,
    } = action;
    let project = due.project.as_str();
    let block = node.is_none();
    let filled = |text: &str| -> Result<String, StoreError> {
        if block {
            let made = card.map(|(id, _)| id);
            crate::automations::fill(tx, text, &workflow.definition.name, event, made)
        } else {
            Ok(text.to_string())
        }
    };
    let mut created_issue = None;
    if let LinkAction::CreateCard {
        title,
        column_id,
        description,
        type_id,
        in_initiative,
    } = &link.action
    {
        let capped = gate::ask(tx, &CreationCap::at(now), due.project_id, due.id)?;
        if !capped.allowed() {
            return Ok(Err(No::Capped(Box::new(capped))));
        }
        let type_id = match (type_id, *card) {
            (Some(id), _) => Some(*id),
            (None, Some((issue_id, _))) => Some(tx.query_row(
                "SELECT type_id FROM issue WHERE id = ?1",
                [issue_id],
                |r| r.get(0),
            )?),
            (None, None) => None,
        };
        let title = if block {
            filled(&title.replace("{{initiative.name}}", "{initiative}"))?
        } else {
            title.clone()
        };
        let initiative =
            (*in_initiative && event.entity_kind == "initiative").then_some(event.entity_id);
        let made = issues::create_for_workflow(
            tx,
            now,
            actor,
            project,
            NewIssue {
                title,
                description: Some(card_description(description, event)),
                type_id,
                column_id: Some(*column_id),
                initiative,
                ..NewIssue::default()
            },
        )?;
        let id: i64 = tx.query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![due.project_id, made.issue.number],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE issue SET workflow_id = ?1, workflow_node = ?2, workflow_run_id = ?3
             WHERE id = ?4",
            params![workflow.id, node.map(|n| &n.key), ended_run(event), id],
        )?;
        created_issue = Some(id);
        return Ok(Ok(Done::Board {
            created_issue,
            run: None,
        }));
    }
    let Some((issue_id, number)) = *card else {
        return Ok(Err(No::Refused("the event has no card".into())));
    };
    let assign = |assignee: Option<i64>| {
        issues::update_issue(
            tx,
            now,
            actor,
            project,
            number,
            IssuePatch {
                assignee_id: Some(assignee),
                ..IssuePatch::default()
            },
        )
    };
    match &link.action {
        // The card was made above.
        LinkAction::StartNode
        | LinkAction::CreateCard { .. }
        | LinkAction::StartAgent { .. }
        | LinkAction::RunTest { .. }
        | LinkAction::RequireTests { .. }
        | LinkAction::RefuseMove { .. }
        | LinkAction::AskTeam { .. } => {
            return Ok(Err(No::Refused("not a board action".into())));
        }
        LinkAction::Delegate => {
            if let Some(name) = crate::teams::holding(tx, issue_id)? {
                return Ok(Err(No::Refused(crate::teams::no_run_note(&name))));
            }
            assign(Some(actor.user_id))?;
        }
        LinkAction::Assign { assignee_id } => {
            assign(*assignee_id)?;
        }
        LinkAction::SendWebhook { webhook } => {
            let send = crate::webhooks::FromWorkflow {
                project_id: due.project_id,
                workflow_id: workflow.id,
                workflow: &workflow.definition.name,
                link: &link.key,
                webhook,
                issue_id,
                trigger: event,
            };
            if let Err(why) = crate::webhooks::send_for_workflow(tx, now, actor.user_id, &send)? {
                return Ok(Err(No::Refused(why)));
            }
        }
        LinkAction::AddLabel { label_id } | LinkAction::RemoveLabel { label_id } => {
            let add = matches!(link.action, LinkAction::AddLabel { .. });
            let card = (issue_id, number);
            crate::automations::set_label(tx, now, actor, project, card, *label_id, add)?;
        }
        LinkAction::Comment { text } => {
            comments::add_workflow_comment(
                tx,
                now,
                actor,
                project,
                number,
                NewComment {
                    body: filled(text)?,
                    parent: None,
                },
            )?;
        }
        LinkAction::Move { column_id } => {
            let target = MoveTarget {
                column_id: *column_id,
                ..MoveTarget::default()
            };
            let (plan, _) = completion::plan_move(tx, actor, project, number, *column_id)?;
            // A rule's refused move leaves no mark, so neither does its block.
            if let Plan::Refuse(refusal @ Refusal::Confirmation { .. }) = plan
                && !(block && workflow.unbudgeted())
            {
                let asked: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM issue_confirmation
                                    WHERE issue_id = ?1 AND state = 'ready')",
                    [issue_id],
                    |r| r.get(0),
                )?;
                // Records the refusal and marks the card, as for an agent.
                if !asked {
                    let note = format!(
                        "Workflow \"{}\" tried to complete this card at link \"{}\". Look at the \
                         work on the card.",
                        workflow.definition.name, link.key
                    );
                    completion::settle_move(
                        tx,
                        now,
                        actor,
                        project,
                        number,
                        target,
                        None,
                        Some(&note),
                    )?;
                }
                return Ok(Ok(Done::AskedPerson(refusal.message())));
            }
            issues::move_issue(tx, now, actor, project, number, target)?;
        }
    }
    Ok(Ok(Done::Board {
        created_issue,
        run: None,
    }))
}

/// The creation cap one more card would pass, in words, and whether it clears
/// by itself. A "run" here is one pass of work through the links; a day is the
/// last 24 hours.
fn cap_reached(
    conn: &Connection,
    now: i64,
    workflow: &Workflow,
    origin: &Origin,
    firing: i64,
) -> Result<Option<(String, Lasting)>, StoreError> {
    let caps = &workflow.definition.caps;
    // The firing asking counts too: the blocks before this one made cards.
    let in_pass: i64 = conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(json_extract(body_json, '$.cards'), 1)), 0)
         FROM workflow_firing
         WHERE workflow_id = ?1
           AND (id = ?2 OR id = ?3 OR json_extract(body_json, '$.origin.root') = ?2)
           AND json_extract(body_json, '$.created_issue') IS NOT NULL",
        params![workflow.id, origin.root, firing],
        |r| r.get(0),
    )?;
    let in_day: i64 = conn.query_row(
        "SELECT COUNT(*) FROM issue WHERE workflow_id = ?1 AND created > ?2",
        params![workflow.id, now.saturating_sub(DAY_MILLIS)],
        |r| r.get(0),
    )?;
    Ok([
        (
            "cards_per_run",
            caps.cards_per_run,
            in_pass,
            Lasting::Permanent,
        ),
        (
            "cards_per_day",
            caps.cards_per_day,
            in_day,
            Lasting::Temporary,
        ),
    ]
    .into_iter()
    .find_map(|(name, max, used, lasting)| {
        (used >= max).then(|| (format!("creation cap {name} reached ({max})"), lasting))
    }))
}

/// A firing as the person deciding it sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Firing {
    pub id: i64,
    pub workflow: String,
    pub link: String,
    /// `KEY-n`.
    pub issue: String,
    /// What the link does, in words.
    pub action: String,
    pub state: String,
    pub reason: String,
}

/// A firing in a workflow's activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Activity {
    #[serde(flatten)]
    pub firing: Firing,
    /// The workflow's version the link was taken from.
    pub version: i64,
    /// The run the link started.
    pub run_id: Option<i64>,
    /// For a stop at a limit: `open`, `dismissed` or `resolved`.
    pub marker: Option<String>,
    pub created: i64,
    /// Absent while the firing is pending or waiting.
    pub decided: Option<i64>,
}

// A firing on a completed initiative has no card yet: it names the initiative.
const FIRINGS: &str = "SELECT f.id, f.workflow_name, f.link_key,
        COALESCE(p.key || '-' || i.number, 'initiative ' || n.name, 'initiative'),
        f.body_json, f.state, f.reason, f.workflow_version, f.run_id, f.marker, f.created,
        f.decided
 FROM workflow_firing f LEFT JOIN issue i ON i.id = f.issue_id
 LEFT JOIN initiative n ON n.id = f.initiative_id JOIN project p ON p.id = f.project_id";

fn entries(
    conn: &Connection,
    rest: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<Activity>, StoreError> {
    let mut stmt = conn.prepare(&format!("{FIRINGS} {rest}"))?;
    let rows = stmt
        .query_map(args, |r| {
            let firing = Firing {
                id: r.get(0)?,
                workflow: r.get(1)?,
                link: r.get(2)?,
                issue: r.get(3)?,
                action: String::new(),
                state: r.get(5)?,
                reason: r.get(6)?,
            };
            let entry = Activity {
                firing,
                version: r.get(7)?,
                run_id: r.get(8)?,
                marker: r.get(9)?,
                created: r.get(10)?,
                decided: r.get(11)?,
            };
            Ok((entry, r.get::<_, String>(4)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(mut entry, body)| {
            // A body that cannot be read ends its firing as `failed`; that
            // one must not hide the rest.
            if let Ok(body) = serde_json::from_str(&body) {
                entry.firing.action = describe(conn, &body)?;
            }
            Ok(entry)
        })
        .collect()
}

fn firings(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<Firing>, StoreError> {
    let rest = format!("WHERE {filter} ORDER BY f.id");
    Ok(entries(conn, &rest, args)?
        .into_iter()
        .map(|entry| entry.firing)
        .collect())
}

/// The firings of a workflow that are still to be decided, oldest first.
pub(crate) fn pending(conn: &Connection, workflow_id: i64) -> Result<Vec<Activity>, StoreError> {
    entries(
        conn,
        "WHERE f.workflow_id = ?1 AND f.state = 'pending' ORDER BY f.id",
        [workflow_id],
    )
}

/// What the links of a workflow did or wait to do, newest first, for whoever
/// may read the workflow. `before` (a firing id) pages back and `limit` is 1 to
/// 200, default 50.
pub fn activity(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    name: &str,
    before: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<Activity>, StoreError> {
    let workflow = workflows::get_workflow(conn, actor, project_key, name)?;
    entries(
        conn,
        "WHERE f.workflow_id = ?1 AND (?2 IS NULL OR f.id < ?2) ORDER BY f.id DESC LIMIT ?3",
        params![workflow.id, before, limit.unwrap_or(50).clamp(1, 200)],
    )
}

fn describe(conn: &Connection, body: &Body) -> Result<String, StoreError> {
    let (node, agent) = body
        .node
        .as_ref()
        .map_or(("none", "none"), |n| (n.key.as_str(), n.agent.as_str()));
    let who = if body.node.is_some() {
        format!("agent {agent}")
    } else {
        "the automation user".to_string()
    };
    let label = |id: i64| -> Result<String, StoreError> {
        Ok(conn
            .query_row("SELECT name FROM label WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| "(deleted)".to_string()))
    };
    let column = |id: i64| -> Result<String, StoreError> {
        Ok(conn
            .query_row("SELECT name FROM \"column\" WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or_else(|| "a deleted column".to_string()))
    };
    let words = |action: &LinkAction| -> Result<String, StoreError> {
        Ok(match action {
            LinkAction::StartNode => format!("start a run of agent {agent} (node {node})"),
            LinkAction::Delegate => format!("delegate this card to agent {agent} (node {node})"),
            LinkAction::CreateCard {
                title, column_id, ..
            } => format!(
                "create the card \"{title}\" in {} as {who}",
                column(*column_id)?
            ),
            LinkAction::Comment { text } => format!("comment as {who}: {text}"),
            LinkAction::Move { column_id } => {
                format!("move this card to {} as {who}", column(*column_id)?)
            }
            LinkAction::Assign { assignee_id: None } => "unassign this card".to_string(),
            LinkAction::Assign {
                assignee_id: Some(id),
            } => {
                let name: Option<String> = conn
                    .query_row("SELECT name FROM user WHERE id = ?1", [id], |r| r.get(0))
                    .optional()?;
                format!(
                    "assign this card to {}",
                    name.as_deref().unwrap_or("(deleted)")
                )
            }
            LinkAction::AddLabel { label_id } => format!("add the label {}", label(*label_id)?),
            LinkAction::RemoveLabel { label_id } => {
                format!("remove the label {}", label(*label_id)?)
            }
            LinkAction::SendWebhook { webhook } => format!("send it to the webhook {webhook}"),
            LinkAction::StartAgent { agent, .. } if agent == CARD_TEAM => {
                "start a run of the card's team".to_string()
            }
            LinkAction::StartAgent { agent, .. } => format!("start a run of agent {agent}"),
            LinkAction::AskTeam { agent, question } => {
                format!("ask the {agent} team for advice: {question}")
            }
            LinkAction::RunTest { definition } => format!("run the test {definition}"),
            LinkAction::RequireTests { .. } => "require tests".to_string(),
            LinkAction::RefuseMove { .. } => "refuse a move".to_string(),
        })
    };
    // Whoever confirms sees everything they let happen.
    let all = body
        .segment()
        .map(|link| words(&link.action))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(all.join("; then "))
}

/// A start of a run that the card has coming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upcoming {
    pub workflow: String,
    pub link: String,
    /// Who is to start: an agent's name. Absent while the card has no team.
    pub who: Option<String>,
    /// When the link's settle time ends.
    pub due: i64,
    pub paused: bool,
}

/// The starts still to come on a card: those a link holds back for its settle
/// time, for a paused workflow, or for the card to get a team. What would end
/// without a start is left out.
pub fn upcoming(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<Upcoming>, StoreError> {
    let pending: Vec<Due> = conn
        .prepare(&format!(
            "{DUE} JOIN issue i ON i.id = f.issue_id
             WHERE p.key = ?1 AND i.number = ?2 AND f.state = 'pending'
               AND i.archived = 0 AND i.column_id = f.column_id
               AND NOT EXISTS (SELECT 1 FROM workflow_batch_item b WHERE b.firing_id = f.id)
             ORDER BY f.due, f.id"
        ))?
        .query_map(params![project_key, number], due_row)?
        .collect::<Result<_, _>>()?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let workflows = workflows::enabled_workflows(conn, project_key)?;
    let mut out = Vec::new();
    for due in pending {
        let Some(workflow) = workflows.iter().find(|w| w.id == due.workflow_id) else {
            continue;
        };
        let Ok(body) = serde_json::from_str::<Body>(&due.body) else {
            continue;
        };
        // It asks a person first, and is shown with what waits for one.
        let asks = body.link.requires_confirmation && body.confirmed_by.is_none();
        if asks || held(conn, due.issue_id, workflow)? {
            continue;
        }
        let Some(agent) = body.segment().find_map(|l| match &l.action {
            LinkAction::StartAgent { agent, .. } => Some(agent.clone()),
            LinkAction::StartNode | LinkAction::Delegate => {
                body.node.as_ref().map(|n| n.agent.clone())
            }
            _ => None,
        }) else {
            continue;
        };
        let who = if agent != CARD_TEAM {
            Some(agent)
        } else {
            match card_team(conn, due.issue_id)? {
                Ok(id) if !at_work(conn, due.issue_id, id)? => Some(conn.query_row(
                    "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id WHERE a.id = ?1",
                    [id],
                    |r| r.get(0),
                )?),
                Err(_) if waits_for_team(conn, &due)? => None,
                _ => continue,
            }
        };
        out.push(Upcoming {
            workflow: workflow.definition.name.clone(),
            link: due.link_key,
            who,
            due: due.due,
            paused: workflow.paused.is_some(),
        });
    }
    Ok(out)
}

/// The firings on a card that wait for a person.
pub fn waiting(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<Firing>, StoreError> {
    firings(
        conn,
        "p.key = ?1 AND i.number = ?2 AND f.state = 'waiting'",
        params![project_key, number],
    )
}

/// The stops at a limit that still wait for a person on a card.
pub fn limit_markers(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<Firing>, StoreError> {
    firings(
        conn,
        "p.key = ?1 AND i.number = ?2 AND f.marker = 'open'",
        params![project_key, number],
    )
}

/// What the marked cards of a project wait for ("workflow <name>: <limit>"),
/// by issue number: for lists, which need no more than that.
pub fn marked_cards(
    conn: &Connection,
    project_key: &str,
) -> Result<HashMap<i64, Vec<String>>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, f.workflow_name, f.reason
         FROM workflow_firing f
         JOIN issue i ON i.id = f.issue_id
         JOIN project p ON p.id = f.project_id
         WHERE p.key = ?1 AND f.marker = 'open' ORDER BY f.id",
    )?;
    let mut cards: HashMap<i64, Vec<String>> = HashMap::new();
    let mut rows = stmt.query([project_key])?;
    while let Some(row) = rows.next()? {
        let (workflow, reason): (String, String) = (row.get(1)?, row.get(2)?);
        cards
            .entry(row.get(0)?)
            .or_default()
            .push(format!("workflow {workflow}: {reason}"));
    }
    Ok(cards)
}

/// A firing's project, workflow, card (none on a completed initiative), link
/// and marker.
type Marked = (i64, i64, Option<i64>, String, Option<String>);

/// A person takes down the marker of a limit stop. The firing stays stopped.
pub fn dismiss(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    firing_id: i64,
) -> Result<Firing, StoreError> {
    if !gates::may_lift(tx, actor, &gates::Lift::Person)? {
        return Err(Rejection::Forbidden(
            "only a person can dismiss a workflow limit marker".into(),
        )
        .into());
    }
    let found: Option<Marked> = tx
        .query_row(
            "SELECT f.project_id, f.workflow_id, f.issue_id, f.link_key, f.marker
             FROM workflow_firing f JOIN project p ON p.id = f.project_id
             WHERE f.id = ?1 AND p.key = ?2",
            params![firing_id, project_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((project_id, workflow_id, issue_id, link, marker)) = found else {
        return Err(Rejection::NotFound("workflow firing".into()).into());
    };
    if marker.as_deref() != Some("open") {
        return Err(
            Rejection::Conflict("this firing has no marker waiting for a person".into()).into(),
        );
    }
    tx.execute(
        "UPDATE workflow_firing SET marker = 'dismissed' WHERE id = ?1",
        [firing_id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project_id),
        "workflow",
        workflow_id,
        "workflow.dismissed",
        &json!({ "firing_id": firing_id, "link": link, "issue_id": issue_id }),
    )?;
    // The dismissal is the limit gate's override: the person lets the card go
    // on without the workflow. Written only over a recorded stop.
    let dismissed = events::latest_event_id(tx)?;
    let subject = Subject::Firing {
        project_id,
        firing_id,
    };
    gates::record_override(
        tx,
        now,
        actor,
        &gates::Override {
            operation: Operation::FollowLink,
            subject,
            gate: LIMITS_GATE,
            lift: gates::Lift::Person,
            reason: "Dismiss: the card goes on without the workflow",
            cause: Some(dismissed),
        },
    )?;
    let lifted = Decision {
        operation: Operation::FollowLink,
        subject,
        blocks: Vec::new(),
    };
    gates::record(tx, now, Some(actor.user_id), &lifted, Some(dismissed))?;
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidAnswer);
    firings(tx, "f.id = ?1", [firing_id])?
        .pop()
        .ok_or_else(|| Rejection::NotFound("workflow firing".into()).into())
}

/// A person lets a waiting link act. The engine does so next, unless the board
/// has moved on since the event.
pub fn confirm(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    firing_id: i64,
) -> Result<Firing, StoreError> {
    answer(tx, now, actor, project_key, firing_id, true)
}

/// A person stops the path at a waiting link: nothing is done.
pub fn reject(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    firing_id: i64,
) -> Result<Firing, StoreError> {
    answer(tx, now, actor, project_key, firing_id, false)
}

fn answer(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    firing_id: i64,
    yes: bool,
) -> Result<Firing, StoreError> {
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden(
            "only a person can confirm or reject a workflow link".into(),
        )
        .into());
    }
    let found: Option<(i64, i64, Option<i64>, String, String)> = tx
        .query_row(
            "SELECT f.project_id, f.workflow_id, f.issue_id, f.link_key, f.state
             FROM workflow_firing f JOIN project p ON p.id = f.project_id
             WHERE f.id = ?1 AND p.key = ?2",
            params![firing_id, project_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((project_id, workflow_id, issue_id, link, state)) = found else {
        return Err(Rejection::NotFound("workflow firing".into()).into());
    };
    if state != "waiting" {
        return Err(Rejection::Conflict(format!(
            "this link is not waiting for confirmation: it is {state}"
        ))
        .into());
    }
    // Confirming would make the server run a command, which is the owner's.
    if yes && !actor.is_owner() {
        let body: String = tx.query_row(
            "SELECT body_json FROM workflow_firing WHERE id = ?1",
            [firing_id],
            |r| r.get(0),
        )?;
        if serde_json::from_str::<Body>(&body)?
            .segment()
            .any(|l| matches!(l.action, LinkAction::RunTest { .. }))
        {
            return Err(Rejection::Forbidden(
                "only the owner can confirm a link that runs a test".into(),
            )
            .into());
        }
    }
    if yes {
        tx.execute(
            "UPDATE workflow_firing
             SET state = 'pending', due = ?1,
                 body_json = json_set(body_json, '$.confirmed_by', ?2)
             WHERE id = ?3",
            params![now, actor.user_id, firing_id],
        )?;
    } else {
        tx.execute(
            "UPDATE workflow_firing
             SET state = 'rejected', decided = ?1,
                 reason = 'rejected by ' || (SELECT name FROM user WHERE id = ?2)
             WHERE id = ?3",
            params![now, actor.user_id, firing_id],
        )?;
    }
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project_id),
        "workflow",
        workflow_id,
        if yes {
            "workflow.confirmed"
        } else {
            "workflow.rejected"
        },
        &json!({ "firing_id": firing_id, "link": link, "issue_id": issue_id }),
    )?;
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidAnswer);
    firings(tx, "f.id = ?1", [firing_id])?
        .pop()
        .ok_or_else(|| Rejection::NotFound("workflow firing".into()).into())
}

/// The workflow link that started a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunStep {
    pub workflow_id: i64,
    /// The workflow's name now; absent once it is deleted.
    pub workflow: Option<String>,
    /// The workflow's version when the link acted.
    pub version: i64,
    pub node: String,
    pub link: String,
    /// Links of the workflow followed to get here, this one included.
    pub round: i64,
    /// The plan version the run was started from; for the validator's run
    /// (empty `link`), the version it checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_version: Option<String>,
}

/// Where a card is in one workflow: the step of the latest run that workflow
/// started on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CardStep {
    pub run_id: i64,
    #[serde(flatten)]
    pub step: RunStep,
}

/// The seven step columns of the run `r`, in the order [`step_row`] reads them.
macro_rules! step_columns {
    () => {
        "r.workflow_id, (SELECT name FROM workflow WHERE id = r.workflow_id),
         r.workflow_version, r.workflow_node, r.workflow_link, r.workflow_round, r.plan_version"
    };
}
pub(crate) use step_columns;

/// `None` for a run that no workflow link started.
pub(crate) fn step_row(row: &Row<'_>, at: usize) -> rusqlite::Result<Option<RunStep>> {
    let Some(workflow_id) = row.get(at)? else {
        return Ok(None);
    };
    Ok(Some(RunStep {
        workflow_id,
        workflow: row.get(at + 1)?,
        version: row.get(at + 2)?,
        node: row.get::<_, Option<String>>(at + 3)?.unwrap_or_default(),
        link: row.get(at + 4)?,
        round: row.get(at + 5)?,
        plan_version: row.get(at + 6)?,
    }))
}

/// One entry for each workflow that started a run on the card.
pub(crate) fn card_steps(conn: &Connection, issue_id: i64) -> Result<Vec<CardStep>, StoreError> {
    let mut stmt = conn.prepare(concat!(
        "SELECT r.id, ",
        step_columns!(),
        " FROM run r
         WHERE r.issue_id = ?1 AND r.workflow_id IS NOT NULL AND r.workflow_link IS NOT ''
           AND r.workflow_node IS NOT NULL
           AND NOT EXISTS (
             SELECT 1 FROM run later WHERE later.issue_id = r.issue_id
                AND later.workflow_id = r.workflow_id AND later.workflow_link IS NOT ''
                AND later.workflow_node IS NOT NULL
                AND later.id > r.id)
         ORDER BY r.workflow_id"
    ))?;
    let rows = stmt.query_map([issue_id], |row| {
        let run_id = row.get(0)?;
        Ok(step_row(row, 1)?.map(|step| CardStep { run_id, step }))
    })?;
    Ok(rows
        .filter_map(Result::transpose)
        .collect::<Result<_, _>>()?)
}

/// The workflow and node that created an issue. The name is absent once the
/// workflow is deleted, the node is empty for an action block.
pub fn created_by(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Option<(Option<String>, String)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT w.name, COALESCE(i.workflow_node, '') FROM issue i
             JOIN project p ON p.id = i.project_id
             LEFT JOIN workflow w ON w.id = i.workflow_id
             WHERE p.key = ?1 AND i.number = ?2 AND i.workflow_id IS NOT NULL",
            params![project_key, number],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}
