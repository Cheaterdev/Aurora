//! The attention inbox: every open decision that waits for a person, derived
//! from the state that already records it. Nothing is copied or stored, so an
//! item goes away by whatever route resolves its cause; there is nothing of
//! the inbox's own to clear.
//!
//! The sources, and what takes each item away:
//!
//! | Kind | Open while | Resolved by |
//! |---|---|---|
//! | `confirmation` | the card is ready for confirmation | Confirm, Send back, a person moving it to a completed column |
//! | `needs_person` | a run ended `needs_person` and is still the card's newest run (also on a completed card) | a person's comment on the card after the run ended, a newer run (an answer queues one, see [`crate::asked::answer_run`]), Dismiss on its question; archiving or canceling the card |
//! | `needs_person` (uncommitted) | a successful run left files uncommitted in its working copy and is still the card's newest run (also on a completed card) | a person's comment on the card after the run ended, a newer run; archiving or canceling the card |
//! | `coordinator_question` | the coordinator asked about a stopped card and the run it asked about is still the card's newest | a newer run, a person's comment or a person moving the card to another column after the question, Dismiss. It takes the place of that run's `run_failed` |
//! | `coordinator_proposal` | a card the coordinator proposed is unanswered, in a backlog column with nobody doing it | Accept, Refuse, giving it a team, moving it on |
//! | `run_failed` | the card's newest run failed, was interrupted or was stopped by a budget | a newer run, a person moving the card to another column after the run ended, Dismiss |
//! | `check_failed` | the check of the whole of a card with subtasks did not pass | a subtask added or reopened; completing, canceling or archiving the card |
//! | `review_request` | a person was asked to review the newest revision of the card's change and has not decided | their decision, a newer revision, the review rejected, the change no longer worked on |
//! | `review_request` (artifact) | the newest revision of a card's artifact is pending review | a person's approval or rejection, a newer revision (which is pending itself) |
//! | `validation_failed` | a validation run failed on the card's change (also on a completed card) | a later run of the same definition on the card passing; archiving or canceling the card |
//! | `outside_paths` | the newest revision of the card's change has files outside its context's paths (also on a completed card) | the owner allowing that revision, the change no longer worked on; archiving or canceling the card |
//! | `link_confirmation` | a workflow link waits for confirmation on the card | Confirm or Reject |
//! | `workflow_limit` | a "Waiting for a person" marker is open on the card | Dismiss, or a person changing the workflow |
//! | `held` | the card carries the hold label of an enabled workflow | removing the label, disabling the workflow, unsetting its hold label |
//! | `idea_questions` | the idea is at `needs_answers` | answering the questions, or dropping the idea |
//! | `idea_breakdown` | the idea is at `breakdown_proposed` | accepting or refusing the breakdown, or dropping the idea |
//!
//! A comment Aurora writes in a person's name, starting with `[Aurora]`, is
//! not that person's answer.
//!
//! Every card source also ends when the card is archived or enters a completed
//! or canceled column, except those marked "also on a completed card".
//! Several signals about the same card or idea collapse
//! into one item; the item shows the most pressing one (the order of [`Kind`])
//! and keeps the others in `signals`. Its age is that of its oldest signal.
//!
//! A `review_request` is personal: only the requested person sees it (the
//! `viewer` of [`items`] and [`count`]). So is a `validation_failed` on a card
//! assigned to a person; every other kind is shared. An agent
//! asked to review gets no inbox item.
//!
//! Each source is one short index scan (see the migration `inbox`), so the
//! cost grows with the number of open decisions, not with the number of cards.
//! [`ranked`] adds the inbox page's order and [`count`] the navigation's
//! number.
//!
//! Only reads. Assignment, deferral and the history of what was done from the
//! inbox are [`crate::inbox_triage`].

use std::collections::BTreeMap;

use rusqlite::{Connection, params_from_iter, types::Value};
use serde::Serialize;

use crate::StoreError;

/// What kind of decision waits. The order is the order of urgency an item
/// shows: the first of its signals in this order is the item's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// An agent finished a card that a person must confirm.
    Confirmation,
    /// A run ended asking a question or after being refused an action.
    NeedsPerson,
    /// The coordinator asks what to do with a card that stopped.
    CoordinatorQuestion,
    /// The coordinator proposes a new card.
    CoordinatorProposal,
    /// The card's newest run failed, was interrupted or was stopped by a
    /// budget.
    RunFailed,
    /// The check of the whole of a card with subtasks did not pass.
    CheckFailed,
    /// The viewer was asked to review the current revision of the card's
    /// change and has not decided yet.
    ReviewRequest,
    /// A validation run failed.
    ValidationFailed,
    /// A revision changes files outside its context's paths.
    OutsidePaths,
    /// A workflow link waits for a person to confirm or reject it.
    LinkConfirmation,
    /// A workflow stopped at a limit and left a "Waiting for a person" marker.
    WorkflowLimit,
    /// The card carries a workflow's hold label.
    Held,
    /// Planning asked questions about an idea.
    IdeaQuestions,
    /// Planning proposed a breakdown of an idea into tasks.
    IdeaBreakdown,
}

impl Kind {
    /// Every kind, most pressing first.
    pub const ALL: [Kind; 14] = [
        Kind::Confirmation,
        Kind::NeedsPerson,
        Kind::CoordinatorQuestion,
        Kind::CoordinatorProposal,
        Kind::RunFailed,
        Kind::CheckFailed,
        Kind::ReviewRequest,
        Kind::ValidationFailed,
        Kind::OutsidePaths,
        Kind::LinkConfirmation,
        Kind::WorkflowLimit,
        Kind::Held,
        Kind::IdeaQuestions,
        Kind::IdeaBreakdown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Confirmation => "confirmation",
            Kind::NeedsPerson => "needs_person",
            Kind::CoordinatorQuestion => "coordinator_question",
            Kind::CoordinatorProposal => "coordinator_proposal",
            Kind::RunFailed => "run_failed",
            Kind::CheckFailed => "check_failed",
            Kind::ReviewRequest => "review_request",
            Kind::ValidationFailed => "validation_failed",
            Kind::OutsidePaths => "outside_paths",
            Kind::LinkConfirmation => "link_confirmation",
            Kind::WorkflowLimit => "workflow_limit",
            Kind::Held => "held",
            Kind::IdeaQuestions => "idea_questions",
            Kind::IdeaBreakdown => "idea_breakdown",
        }
    }

    pub fn parse(text: &str) -> Option<Kind> {
        Some(match text {
            "confirmation" => Kind::Confirmation,
            "needs_person" => Kind::NeedsPerson,
            "coordinator_question" => Kind::CoordinatorQuestion,
            "coordinator_proposal" => Kind::CoordinatorProposal,
            "run_failed" => Kind::RunFailed,
            "check_failed" => Kind::CheckFailed,
            "review_request" => Kind::ReviewRequest,
            "validation_failed" => Kind::ValidationFailed,
            "outside_paths" => Kind::OutsidePaths,
            "link_confirmation" => Kind::LinkConfirmation,
            "workflow_limit" => Kind::WorkflowLimit,
            "held" => Kind::Held,
            "idea_questions" => Kind::IdeaQuestions,
            "idea_breakdown" => Kind::IdeaBreakdown,
            _ => return None,
        })
    }
}

/// What an item is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    Card,
    Idea,
}

impl SubjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SubjectKind::Card => "card",
            SubjectKind::Idea => "idea",
        }
    }

    pub fn parse(text: &str) -> Option<SubjectKind> {
        match text {
            "card" => Some(SubjectKind::Card),
            "idea" => Some(SubjectKind::Idea),
            _ => None,
        }
    }
}

/// One cause of an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Signal {
    pub kind: Kind,
    /// Since when it waits, in milliseconds.
    pub since: i64,
    /// One plain sentence: why a person is needed.
    pub reason: String,
    /// What does not go on until a person acts.
    pub blocks: String,
    /// The run of `needs_person`, `coordinator_question` and `run_failed`.
    pub run_id: Option<i64>,
    /// The workflow firing of `link_confirmation` and `workflow_limit`.
    pub firing_id: Option<i64>,
    /// The review of `review_request`.
    pub review_id: Option<i64>,
    /// The page the signal is settled on, when it is not the item's own
    /// page: the card's change for `review_request`.
    pub link: Option<String>,
}

/// One card or idea that waits for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    /// The kind of the most pressing signal.
    pub kind: Kind,
    /// The project's key.
    pub project: String,
    pub subject: SubjectKind,
    /// The card's or the idea's number in its project.
    pub number: i64,
    /// `KEY-n` for a card, `KEY idea n` for an idea.
    pub label: String,
    pub title: String,
    /// The page of the card or the idea.
    pub link: String,
    /// The oldest signal's start, in milliseconds.
    pub since: i64,
    /// `now - since`, never below 0.
    pub age_ms: i64,
    /// The most pressing signal's reason.
    pub reason: String,
    /// The most pressing signal's `blocks`.
    pub blocks: String,
    /// Every signal, most pressing first, then oldest first.
    pub signals: Vec<Signal>,
}

impl Item {
    /// Whether any of its signals is of this kind: what the inbox's kind
    /// filter matches.
    pub fn has_signal(&self, kind: Kind) -> bool {
        self.signals.iter().any(|s| s.kind == kind)
    }
}

/// A card that still needs anything: not archived, not finished.
macro_rules! open_card {
    () => {
        "i.archived = 0 AND c.state_type NOT IN ('completed', 'canceled')"
    };
}

/// A run `r` of card `i` in column `c` that still waits for a person: the
/// inbox's `needs_person` item and the card's open question (see
/// [`crate::asked`]).
macro_rules! unanswered_run {
    () => {
        "r.outcome = 'needs_person' AND r.question_id IS NULL AND r.dismissed IS NULL
       AND i.archived = 0 AND c.state_type <> 'canceled'
       AND NOT EXISTS (SELECT 1 FROM run n WHERE n.issue_id = r.issue_id AND n.id > r.id
                       AND n.question_id IS NULL
                       -- A second try that never started answers nothing.
                       AND NOT (n.restart_of IS r.id AND n.status = 'canceled'
                                AND n.started IS NULL))
       AND NOT EXISTS (SELECT 1 FROM comment m JOIN user h ON h.id = m.author_id
                       WHERE m.issue_id = r.issue_id AND m.deleted IS NULL
                         AND h.kind = 'human' AND m.body NOT LIKE '[Aurora]%'
                         AND m.created >= COALESCE(r.finished, r.created))"
    };
}
pub(crate) use unanswered_run;

/// Every open signal: kind, project key, subject, number, title, since, reason,
/// blocks, run, firing. Each branch starts from an index on its own state.
const SIGNALS: &str = concat!(
    "SELECT 'confirmation' AS kind, p.key AS project, 'card' AS subject, i.number, i.title,
            ic.changed AS since,
            CASE WHEN ic.note = '' THEN 'an agent finished the card; a person must confirm it'
                 ELSE 'ready for confirmation: ' || ic.note END AS reason,
            'the card is not completed until a person confirms it' AS blocks,
            NULL AS run_id, NULL AS firing_id, NULL AS review_id, NULL AS for_user
     FROM issue_confirmation ic
     JOIN issue i ON i.id = ic.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE ic.state = 'ready' AND ",
    open_card!(),
    "
     UNION ALL
     SELECT 'needs_person', p.key, 'card', i.number, i.title,
            COALESCE(r.finished, r.created),
            'the run of ' || u.name || ' ended needing a person'
                || CASE WHEN COALESCE(r.outcome_reason, '') = '' THEN ''
                        ELSE ': ' || r.outcome_reason END
                || COALESCE(' (' || json_extract(r.outcome_detail, '$.why') || ')', '')
                || CASE WHEN json_extract(r.outcome_detail, '$.second_try')
                        THEN '; it was already tried once more' ELSE '' END,
            'the agent does not go on with the card until someone answers',
            r.id, NULL, NULL, NULL
     FROM run r
     JOIN issue i ON i.id = r.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     JOIN agent a ON a.id = r.agent_id
     JOIN user u ON u.id = a.user_id
     WHERE ",
    unanswered_run!(),
    "
     UNION ALL
     SELECT 'needs_person', p.key, 'card', i.number, i.title,
            COALESCE(r.finished, r.created),
            'the run of ' || u.name || ' succeeded but left '
                || json_extract(r.repo_evidence, '$.uncommitted_count')
                || ' file(s) uncommitted in its working copy',
            'the files are not in the card''s change, so they cannot be reviewed or integrated',
            r.id, NULL, NULL, NULL
     FROM run r INDEXED BY run_left_uncommitted
     JOIN issue i ON i.id = r.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     JOIN agent a ON a.id = r.agent_id
     JOIN user u ON u.id = a.user_id
     WHERE r.outcome = 'success'
       AND json_extract(r.repo_evidence, '$.uncommitted_count') > 0
       AND i.archived = 0 AND c.state_type <> 'canceled'
       AND NOT EXISTS (SELECT 1 FROM run n WHERE n.issue_id = r.issue_id AND n.id > r.id
                       AND n.question_id IS NULL)
       AND NOT EXISTS (SELECT 1 FROM comment m JOIN user h ON h.id = m.author_id
                       WHERE m.issue_id = r.issue_id AND m.deleted IS NULL
                         AND h.kind = 'human' AND m.body NOT LIKE '[Aurora]%'
                         AND m.created >= COALESCE(r.finished, r.created))
     UNION ALL
     SELECT 'coordinator_question', p.key, 'card', i.number, i.title,
            f.asked, f.question,
            'the coordinator does nothing more with the card until you decide',
            r.id, NULL, NULL, NULL
     FROM coordinator_follow f INDEXED BY coordinator_follow_asked
     JOIN run r ON r.id = f.asked_run_id
     JOIN issue i ON i.id = f.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE f.asked IS NOT NULL AND r.dismissed IS NULL AND ",
    open_card!(),
    "
       AND NOT EXISTS (SELECT 1 FROM run n WHERE n.issue_id = r.issue_id AND n.id > r.id
                       AND n.question_id IS NULL)
       AND NOT EXISTS (SELECT 1 FROM comment m JOIN user h ON h.id = m.author_id
                       WHERE m.issue_id = r.issue_id AND m.deleted IS NULL
                         AND h.kind = 'human' AND m.body NOT LIKE '[Aurora]%'
                         AND m.created >= f.asked)
       AND NOT EXISTS (SELECT 1 FROM event e JOIN user h ON h.id = e.actor_id
                       WHERE e.entity_kind = 'issue' AND e.entity_id = r.issue_id
                         AND e.kind = 'issue.moved' AND h.kind = 'human'
                         AND e.time >= f.asked
                         AND json_extract(e.payload_json, '$.from.column_id')
                             <> json_extract(e.payload_json, '$.to.column_id'))
     UNION ALL
     SELECT 'coordinator_proposal', p.key, 'card', i.number, i.title,
            cp.created, 'the coordinator proposes this card',
            'nothing is done on it until you accept it',
            NULL, NULL, NULL, NULL
     FROM coordinator_proposal cp INDEXED BY coordinator_proposal_waiting
     JOIN issue i ON i.id = cp.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE cp.state = 'waiting' AND i.assignee_id IS NULL AND i.archived = 0
       AND c.state_type = 'backlog'
     UNION ALL
     SELECT 'run_failed', p.key, 'card', i.number, i.title,
            COALESCE(r.finished, r.created),
            'the run of ' || u.name
                || CASE r.outcome WHEN 'failed' THEN ' failed'
                                  WHEN 'interrupted' THEN ' was interrupted'
                                  ELSE ' was stopped by a budget' END
                || CASE WHEN COALESCE(r.outcome_reason, '') = '' THEN ''
                        ELSE ': ' || r.outcome_reason END,
            'nothing more is done on the card until it is run again',
            r.id, NULL, NULL, NULL
     FROM run r INDEXED BY run_ended_badly
     JOIN issue i ON i.id = r.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     JOIN agent a ON a.id = r.agent_id
     JOIN user u ON u.id = a.user_id
     WHERE r.outcome IN ('failed', 'interrupted', 'stopped_by_budget')
       AND r.dismissed IS NULL AND r.question_id IS NULL AND ",
    open_card!(),
    "
       AND NOT EXISTS (SELECT 1 FROM run n WHERE n.issue_id = r.issue_id AND n.id > r.id
                       AND n.question_id IS NULL)
       AND NOT EXISTS (SELECT 1 FROM event e JOIN user h ON h.id = e.actor_id
                       WHERE e.entity_kind = 'issue' AND e.entity_id = r.issue_id
                         AND e.kind = 'issue.moved' AND h.kind = 'human'
                         AND e.time >= COALESCE(r.finished, r.created)
                         AND json_extract(e.payload_json, '$.from.column_id')
                             <> json_extract(e.payload_json, '$.to.column_id'))
       AND NOT EXISTS (SELECT 1 FROM coordinator_follow f INDEXED BY coordinator_follow_asked
                       WHERE f.asked_run_id = r.id AND f.asked IS NOT NULL)
     UNION ALL
     SELECT 'check_failed', p.key, 'card', i.number, i.title,
            w.updated,
            'the check of the whole feature did not pass; the card''s comments say why',
            'the card is not completed until a task is added or a person completes it',
            NULL, NULL, NULL, NULL
     FROM whole_check w
     JOIN issue i ON i.id = w.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE w.state = 'failed' AND ",
    open_card!(),
    "
     UNION ALL
     SELECT 'review_request', p.key, 'card', i.number, i.title,
            rr.requested,
            CASE WHEN q.name IS NULL THEN 'you were asked to review the change'
                 ELSE q.name || ' asked you to review the change' END
                || CASE WHEN COALESCE(cr.subject, '') = '' THEN ''
                        ELSE ': ' || cr.subject END,
            'the change waits for your review decision',
            NULL, NULL, rv.id, rr.user_id
     FROM change ch
     JOIN change_revision cr
       ON cr.id = (SELECT MAX(x.id) FROM change_revision x WHERE x.change_id = ch.id)
     JOIN review rv ON rv.revision_id = cr.id
     JOIN review_reviewer rr ON rr.review_id = rv.id
     LEFT JOIN user q ON q.id = rr.requested_by AND q.id <> rr.user_id
     JOIN issue i ON i.id = ch.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE ch.state IN ('open', 'published') AND rv.state <> 'rejected'
       AND rr.kind = 'person' AND ",
    open_card!(),
    "
       AND NOT EXISTS (SELECT 1 FROM review_decision d
                       WHERE d.review_id = rv.id AND d.actor_id = rr.user_id)
     UNION ALL
     SELECT 'review_request', p.key, 'card', i.number, i.title,
            ar.created,
            'revision ' || ar.number || ' of the artifact \"' || a.name || '\" waits for review',
            'the artifact is not approved until a person decides',
            NULL, NULL, NULL, NULL
     FROM artifact_revision ar
     JOIN artifact a ON a.id = ar.artifact_id
     JOIN issue i ON i.id = a.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE ar.review_state = 'pending'
       AND ar.number = (SELECT MAX(x.number) FROM artifact_revision x
                        WHERE x.artifact_id = a.id)
       AND ",
    open_card!(),
    "
     UNION ALL
     SELECT 'validation_failed', p.key, 'card', i.number, i.title,
            r.finished,
            'validation \"' || json_extract(r.definition, '$.name') || '\" failed on revision '
                || substr(COALESCE(r.tested, v.revision), 1, 12)
                || COALESCE((SELECT ', in a batch covering ' || group_concat(t.label, ', ')
                             FROM (SELECT p.key || '-' || ci.number AS label
                                   FROM validation_run_covers vc
                                   JOIN issue ci ON ci.id = vc.issue_id
                                   WHERE vc.run_id = r.id ORDER BY ci.number) t), ''),
            'the change is not validated until a later run of the definition passes',
            NULL, NULL, NULL,
            (SELECT u.id FROM user u WHERE u.kind = 'human' AND u.id = COALESCE(
                (SELECT h.personal_of FROM human_team h WHERE h.user_id = i.assignee_id),
                i.assignee_id))
     FROM validation_run r
     JOIN change_revision v ON v.id = r.revision_id
     JOIN change ch ON ch.id = v.change_id
     JOIN issue i ON i.id = ch.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE r.state = 'failed' AND i.archived = 0 AND c.state_type <> 'canceled'
       AND NOT EXISTS (SELECT 1 FROM validation_run n
                       JOIN change_revision nv ON nv.id = n.revision_id
                       JOIN change nc ON nc.id = nv.change_id
                       WHERE n.definition_id = r.definition_id AND n.id > r.id
                         AND n.state IN ('passed', 'failed') AND nc.issue_id = i.id)
     UNION ALL
     SELECT 'outside_paths', p.key, 'card', i.number, i.title,
            cr.created,
            'the change touches files outside its context''s paths: '
                || COALESCE((SELECT group_concat(f.value, ', ')
                             FROM (SELECT DISTINCT j.value AS value
                                   FROM change_revision x
                                   JOIN run xr ON xr.id = x.run_id, json_each(xr.outside_paths) j
                                   WHERE x.change_id = ch.id ORDER BY 1) f),
                            'the list of changed files is incomplete'),
            'the revision is not approved or integrated until the owner allows it',
            NULL, NULL, NULL, NULL
     FROM change ch
     JOIN change_revision cr
       ON cr.id = (SELECT MAX(x.id) FROM change_revision x WHERE x.change_id = ch.id)
     JOIN issue i ON i.id = ch.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE ch.state IN ('open', 'published') AND i.archived = 0 AND c.state_type <> 'canceled'
       AND EXISTS (SELECT 1 FROM change_revision x JOIN run xr ON xr.id = x.run_id
                   WHERE x.change_id = ch.id AND xr.write_limit IS NOT NULL
                     AND (xr.outside_paths <> '[]' OR xr.changed_paths_cut <> 0))
       AND NOT EXISTS (SELECT 1 FROM path_override o
                       WHERE o.change_id = ch.id AND o.revision_id = cr.id)
     UNION ALL
     SELECT 'link_confirmation', p.key, 'card', i.number, i.title,
            COALESCE(f.decided, f.due, f.created),
            'workflow \"' || f.workflow_name || '\", link \"' || f.link_key
                || '\" waits for confirmation',
            'the link does not act until a person confirms or rejects it',
            NULL, f.id, NULL, NULL
     FROM workflow_firing f
     JOIN issue i ON i.id = f.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE f.state = 'waiting' AND ",
    open_card!(),
    "
     UNION ALL
     SELECT 'workflow_limit', p.key, 'card', i.number, i.title,
            COALESCE(f.decided, f.due, f.created),
            'workflow \"' || f.workflow_name || '\" is waiting for a person: ' || f.reason,
            'workflow \"' || f.workflow_name || '\" does not follow link \"' || f.link_key
                || '\" on the card until a person dismisses the marker or changes the workflow',
            NULL, f.id, NULL, NULL
     FROM workflow_firing f
     JOIN issue i ON i.id = f.issue_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE f.marker = 'open' AND ",
    open_card!(),
    "
     UNION ALL
     SELECT 'held', p.key, 'card', i.number, i.title,
            COALESCE((SELECT MAX(e.time) FROM event e
                      WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                        AND (e.kind = 'issue.created'
                             OR json_extract(e.payload_json, '$.changes.labels') IS NOT NULL)),
                     i.updated),
            'the card carries the label \"' || l.name || '\", which holds it',
            'workflow \"' || w.name || '\" ignores the card until the label is removed',
            NULL, NULL, NULL, NULL
     FROM workflow w
     JOIN label l ON l.id = w.hold_label
     JOIN issue_label il ON il.label_id = w.hold_label
     JOIN issue i ON i.id = il.issue_id AND i.project_id = w.project_id
     JOIN \"column\" c ON c.id = i.column_id
     JOIN project p ON p.id = i.project_id
     WHERE w.enabled = 1 AND w.hold_label IS NOT NULL AND ",
    open_card!(),
    "
"
);

/// The numbers of the project's cards that already wait for a person for
/// another reason than a stopped run.
pub(crate) fn asked_elsewhere(
    conn: &Connection,
    project: &str,
) -> Result<std::collections::HashSet<i64>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT number FROM ({SIGNALS}) WHERE project = ?1 AND subject = 'card'
             AND kind NOT IN ('run_failed', 'coordinator_question')"
    ))?;
    let numbers = stmt
        .query_map([project], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(numbers)
}

/// The union of every source, for the query-plan test.
#[cfg(test)]
pub(crate) fn signals_sql() -> &'static str {
    SIGNALS
}

struct Row {
    kind: Kind,
    project: String,
    subject: SubjectKind,
    number: i64,
    title: String,
    signal: Signal,
}

/// Every open decision, one item per card or idea, oldest first. `allowed`
/// limits them to those project keys (`None`: every project, an empty list:
/// none). `viewer` adds the personal items of that user; `None` lists only
/// the shared ones.
pub fn items(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
    viewer: Option<i64>,
) -> Result<Vec<Item>, StoreError> {
    let mut filter = String::from(" WHERE (s.for_user IS NULL OR s.for_user IS ?)");
    let mut values: Vec<Value> = vec![viewer.into()];
    match allowed {
        None => {}
        Some([]) => return Ok(Vec::new()),
        Some(keys) => {
            filter.push_str(&format!(
                " AND s.project IN ({})",
                vec!["?"; keys.len()].join(", ")
            ));
            values.extend(keys.iter().map(|key| Value::from(key.clone())));
        }
    }
    let mut stmt = conn.prepare(&format!("SELECT * FROM ({SIGNALS}) s{filter}"))?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |r| {
        let kind_text: String = r.get(0)?;
        let subject_text: String = r.get(2)?;
        let kind = Kind::parse(&kind_text).ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(0, kind_text, rusqlite::types::Type::Text)
        })?;
        let subject = if subject_text == "idea" {
            SubjectKind::Idea
        } else {
            SubjectKind::Card
        };
        Ok(Row {
            kind,
            project: r.get(1)?,
            subject,
            number: r.get(3)?,
            title: r.get(4)?,
            signal: Signal {
                kind,
                since: r.get(5)?,
                reason: r.get(6)?,
                blocks: r.get(7)?,
                run_id: r.get(8)?,
                firing_id: r.get(9)?,
                review_id: r.get(10)?,
                link: None,
            },
        })
    })?;

    let mut grouped: BTreeMap<(String, SubjectKind, i64), (String, Vec<Signal>)> = BTreeMap::new();
    for row in rows {
        let row = row?;
        debug_assert_eq!(row.kind, row.signal.kind);
        grouped
            .entry((row.project, row.subject, row.number))
            .or_insert_with(|| (row.title, Vec::new()))
            .1
            .push(row.signal);
    }

    let mut items: Vec<Item> = Vec::with_capacity(grouped.len());
    for ((project, subject, number), (title, mut signals)) in grouped {
        signals.sort_by_key(|s| (s.kind, s.since, s.run_id, s.firing_id));
        for signal in signals.iter_mut().filter(|s| s.kind == Kind::ReviewRequest) {
            signal.link = Some(if signal.review_id.is_some() {
                format!("/p/{project}/{number}/changes#change-review")
            } else {
                format!("/p/{project}/{number}/artifacts")
            });
        }
        let Some(first) = signals.first() else {
            continue;
        };
        let since = signals.iter().map(|s| s.since).min().unwrap_or(first.since);
        let (label, link) = match subject {
            SubjectKind::Card => (
                format!("{project}-{number}"),
                format!("/p/{project}/{number}"),
            ),
            SubjectKind::Idea => (
                format!("{project} idea {number}"),
                format!("/p/{project}/ideas/{number}"),
            ),
        };
        items.push(Item {
            kind: first.kind,
            reason: first.reason.clone(),
            blocks: first.blocks.clone(),
            project,
            subject,
            number,
            label,
            title,
            link,
            since,
            age_ms: now.saturating_sub(since).max(0),
            signals,
        });
    }
    // The BTreeMap already orders by project, subject and number, so a stable
    // sort keeps that as the tie-break.
    items.sort_by_key(|item| item.since);
    Ok(items)
}

/// How many items wait in every project for `viewer`: what [`items`] would list, less the
/// ones put aside until a later day (see [`crate::inbox_triage`]), counted
/// without building them.
pub fn count(conn: &Connection, now: i64, viewer: Option<i64>) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT COUNT(*)
             FROM (SELECT project, subject, number, MIN(since) AS since
                   FROM ({SIGNALS}) WHERE for_user IS NULL OR for_user IS ?2
                   GROUP BY project, subject, number) s
             WHERE NOT EXISTS (
                 SELECT 1 FROM inbox_triage t JOIN project p ON p.id = t.project_id
                 WHERE p.key = s.project AND t.subject = s.subject AND t.number = s.number
                   AND t.deferred_until > ?1 AND t.deferred >= s.since)"
        ),
        rusqlite::params![now, viewer],
        |r| r.get(0),
    )?)
}

/// The open cards that wait on a card through `blocks` links, directly or
/// through other open cards. A finished card ends the chain: what waits on it
/// waits on it, not on the card before it.
const BLOCKED_WORK: &str = concat!(
    "WITH RECURSIVE waiting(id) AS (
         SELECT l.to_issue_id
         FROM issue_link l
         JOIN issue i ON i.id = l.to_issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE l.kind = 'blocks' AND ",
    open_card!(),
    "
           AND l.from_issue_id = (SELECT f.id FROM issue f JOIN project p ON p.id = f.project_id
                                  WHERE p.key = ?1 AND f.number = ?2)
         UNION
         SELECT l.to_issue_id
         FROM waiting w
         JOIN issue_link l ON l.from_issue_id = w.id AND l.kind = 'blocks'
         JOIN issue i ON i.id = l.to_issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE ",
    open_card!(),
    "
     )
     SELECT COUNT(*) FROM waiting"
);

/// An item and the number of open cards that wait on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ranked {
    #[serde(flatten)]
    pub item: Item,
    /// Open cards that wait on the item's card through `blocks` links,
    /// directly or not. Always 0 for an idea.
    pub blocked_cards: i64,
}

/// [`items`] in the inbox's order: the item that holds up the most open cards
/// first, then the oldest; equal ones by project, subject and number.
pub fn ranked(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
    viewer: Option<i64>,
) -> Result<Vec<Ranked>, StoreError> {
    let mut stmt = conn.prepare_cached(BLOCKED_WORK)?;
    let mut ranked = Vec::new();
    for item in items(conn, now, allowed, viewer)? {
        let blocked_cards = match item.subject {
            SubjectKind::Card => {
                stmt.query_row(rusqlite::params![item.project, item.number], |r| r.get(0))?
            }
            SubjectKind::Idea => 0,
        };
        ranked.push(Ranked {
            item,
            blocked_cards,
        });
    }
    // Stable: `items` is already oldest first with the tie-break above.
    ranked.sort_by_key(|r| std::cmp::Reverse(r.blocked_cards));
    Ok(ranked)
}
