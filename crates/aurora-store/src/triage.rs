//! What triage decides about a card in the wanted column. One call applies one
//! outcome with the same functions as separate requests would, in the caller's
//! transaction, so a refused part leaves nothing behind. Every outcome leaves a
//! comment with the reason and an `issue.triaged` event. The stored original
//! text is never touched.

use rusqlite::{OptionalExtension, Transaction};
use serde::Deserialize;
use serde_json::json;

use crate::StoreError;
use crate::areas;
use crate::auth::{Principal, Role};
use crate::comments::{self, NewComment};
use crate::intake::{self, MarkPatch};
use crate::issues::{self, IssueDetail, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, StateType, emit, get_project, invalid};
use crate::workflow_engine::mentions_agent;

/// The most cards one split may make.
pub const MAX_SPLIT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Refined and moved into the working list through the gate.
    Ready,
    /// Stays in the wanted column with the questions, given back to its author.
    NeedsInfo,
    /// Replaced by several cards.
    Split,
    /// Linked to the card it repeats, and canceled.
    Duplicate,
    /// Parked in a backlog column other than the wanted one.
    Backlog,
    /// Canceled.
    Reject,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Ready => "ready",
            Outcome::NeedsInfo => "needs_info",
            Outcome::Split => "split",
            Outcome::Duplicate => "duplicate",
            Outcome::Backlog => "backlog",
            Outcome::Reject => "reject",
        }
    }
}

/// One card of a split.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub title: String,
    pub description: String,
    pub type_id: Option<i64>,
    #[serde(default)]
    pub labels: Vec<i64>,
    /// `true`: it passes the gate into the working list. Otherwise it waits
    /// for triage.
    #[serde(default)]
    pub ready: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Triage {
    pub outcome: Outcome,
    pub reason: String,
    /// The refined text, type and labels; allowed with `ready` only.
    pub title: Option<String>,
    pub description: Option<String>,
    pub type_id: Option<i64>,
    pub labels: Option<Vec<i64>>,
    /// The parts of the code the card touches, the full list.
    pub areas: Option<Vec<String>>,
    /// Numbers of cards that block this one.
    #[serde(default)]
    pub blocked_by: Vec<i64>,
    /// Numbers of related cards.
    #[serde(default)]
    pub related: Vec<i64>,
    /// Why the card needs no blocking or related link.
    pub standalone_reason: Option<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    /// The card this one repeats.
    pub duplicate_of: Option<i64>,
    #[serde(default)]
    pub cards: Vec<Part>,
}

fn check_shape(triage: &Triage) -> Result<(), StoreError> {
    let outcome = triage.outcome;
    if triage.reason.trim().is_empty() {
        return Err(invalid("reason is required"));
    }
    let refines = triage.title.is_some()
        || triage.description.is_some()
        || triage.type_id.is_some()
        || triage.labels.is_some()
        || triage.areas.is_some()
        || !triage.blocked_by.is_empty()
        || !triage.related.is_empty()
        || triage.standalone_reason.is_some();
    if refines && outcome != Outcome::Ready {
        return Err(invalid(
            "title, description, type_id, labels, areas, blocked_by, related and \
             standalone_reason go with the outcome ready only",
        ));
    }
    let asked = triage.questions.iter().any(|q| !q.trim().is_empty());
    if (outcome == Outcome::NeedsInfo) != asked {
        return Err(invalid("questions go with the outcome needs_info"));
    }
    if (outcome == Outcome::Duplicate) != triage.duplicate_of.is_some() {
        return Err(invalid("duplicate_of goes with the outcome duplicate"));
    }
    let parts = triage.cards.len();
    if outcome == Outcome::Split {
        if !(2..=MAX_SPLIT).contains(&parts) {
            return Err(invalid(format!("a split needs 2 to {MAX_SPLIT} cards")));
        }
    } else if parts > 0 {
        return Err(invalid("cards go with the outcome split"));
    }
    Ok(())
}

/// Applies one outcome to a card in the wanted column. For people and the
/// project's triage agent.
pub fn apply(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    triage: Triage,
) -> Result<IssueDetail, StoreError> {
    let project = get_project(tx, project_key)?;
    let settings = intake::settings_of(tx, project.id)?;
    let by_agent = actor.role == Role::Agent;
    if by_agent && settings.triage_agent_id != Some(actor.user_id) {
        return Err(crate::Rejection::Forbidden(
            "only a person or the triage agent of the project can triage a card".into(),
        )
        .into());
    }
    let card = issues::get_issue(tx, project_key, number)?;
    let waiting = settings.enabled && settings.wanted_column_id == Some(card.issue.column_id);
    if !waiting || card.issue.archived {
        return Err(projects::conflict(
            "only a card in the wanted column can be triaged",
        ));
    }
    check_shape(&triage)?;
    // A mention would start an agent, which is not what triage is for.
    if by_agent {
        let mut written = vec![triage.reason.as_str()];
        written.extend(triage.questions.iter().map(String::as_str));
        written.extend(triage.cards.iter().map(|c| c.description.as_str()));
        if let Some(new) = &triage.description
            && !mentions_agent(tx, &card.issue.description)?
        {
            written.push(new);
        }
        for text in written {
            if mentions_agent(tx, text)? {
                return Err(invalid("triage text may not mention an agent"));
            }
        }
    }
    let columns = projects::list_columns(tx, project_key)?;
    let first = |state: StateType| {
        columns
            .iter()
            .find(|c| c.state_type == state && Some(c.id) != settings.wanted_column_id)
            .map(|c| c.id)
            .ok_or_else(|| invalid("the project has no column for this outcome"))
    };
    let move_to = |number: i64, column_id: i64| {
        let target = MoveTarget {
            column_id,
            before: None,
            after: None,
            position: None,
            skip_reason: None,
        };
        issues::move_issue(tx, now, actor, project_key, number, target)
    };

    let mut comment = format!(
        "Triage: {}. {}",
        triage.outcome.name(),
        triage.reason.trim()
    );
    let mut made = Vec::new();
    let to = match triage.outcome {
        Outcome::Ready => {
            let patch = IssuePatch {
                title: triage.title.clone(),
                description: triage.description.clone().map(Some),
                type_id: triage.type_id,
                labels: triage.labels.clone(),
                ..IssuePatch::default()
            };
            if patch.title.is_some()
                || patch.description.is_some()
                || patch.type_id.is_some()
                || patch.labels.is_some()
            {
                issues::update_issue(tx, now, actor, project_key, number, patch)?;
            }
            if let Some(list) = &triage.areas {
                areas::set_areas(tx, now, actor, project_key, number, list)?;
            }
            for &blocker in &triage.blocked_by {
                links::add_link(
                    tx,
                    now,
                    actor,
                    project_key,
                    blocker,
                    number,
                    LinkKind::Blocks,
                )?;
            }
            for &other in &triage.related {
                links::add_link(
                    tx,
                    now,
                    actor,
                    project_key,
                    number,
                    other,
                    LinkKind::Relates,
                )?;
            }
            let marks = MarkPatch {
                links_reviewed: Some(true),
                standalone_reason: triage.standalone_reason.clone().map(Some),
                open_question: Some(None),
                triaging: None,
            };
            intake::mark(tx, now, actor, project_key, number, marks)?;
            Some(first(StateType::Unstarted)?)
        }
        Outcome::NeedsInfo => {
            let questions: Vec<&str> = triage
                .questions
                .iter()
                .map(|q| q.trim())
                .filter(|q| !q.is_empty())
                .collect();
            for question in &questions {
                comment.push_str("\n- ");
                comment.push_str(question);
            }
            let author = card.original.as_ref().map(|o| o.author_id);
            if let Some(author) = author {
                let name: Option<String> = tx
                    .query_row("SELECT name FROM user WHERE id = ?1", [author], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if let Some(name) = name {
                    comment.push_str(&format!("\n\n@{name}"));
                }
                let patch = IssuePatch {
                    assignee_id: Some(Some(author)),
                    ..IssuePatch::default()
                };
                issues::update_issue(tx, now, actor, project_key, number, patch)?;
            }
            // The mark holds a short text; the comment has every question.
            let open: String = questions
                .join(" ")
                .chars()
                .take(intake::MAX_REASON_CHARS)
                .collect();
            let marks = MarkPatch {
                open_question: Some(Some(open)),
                ..MarkPatch::default()
            };
            intake::mark(tx, now, actor, project_key, number, marks)?;
            None
        }
        Outcome::Split => {
            let wanted = card.issue.column_id;
            for part in &triage.cards {
                let new = NewIssue {
                    title: part.title.clone(),
                    description: Some(part.description.clone()),
                    type_id: Some(part.type_id.unwrap_or(card.issue.type_id)),
                    column_id: Some(wanted),
                    labels: part.labels.clone(),
                    ..NewIssue::default()
                };
                let child = issues::create_issue(tx, now, actor, project_key, new)?
                    .issue
                    .number;
                links::add_link(
                    tx,
                    now,
                    actor,
                    project_key,
                    number,
                    child,
                    LinkKind::Relates,
                )?;
                if part.ready {
                    let marks = MarkPatch {
                        links_reviewed: Some(true),
                        ..MarkPatch::default()
                    };
                    intake::mark(tx, now, actor, project_key, child, marks)?;
                    move_to(child, first(StateType::Unstarted)?)?;
                }
                made.push(child);
            }
            let list: Vec<String> = made
                .iter()
                .map(|n| format!("{}-{n}", project.key))
                .collect();
            comment.push_str(&format!("\n\nSplit into {}.", list.join(", ")));
            Some(first(StateType::Canceled)?)
        }
        Outcome::Duplicate => {
            let other = triage.duplicate_of.unwrap_or_default();
            links::add_link(
                tx,
                now,
                actor,
                project_key,
                number,
                other,
                LinkKind::Duplicates,
            )?;
            comment.push_str(&format!("\n\nDuplicate of {}-{other}.", project.key));
            Some(first(StateType::Canceled)?)
        }
        Outcome::Backlog => Some(first(StateType::Backlog)?),
        Outcome::Reject => Some(first(StateType::Canceled)?),
    };
    comments::add_comment(
        tx,
        now,
        actor,
        project_key,
        number,
        NewComment {
            body: comment,
            parent: None,
        },
    )?;
    if let Some(column_id) = to {
        move_to(number, column_id)?;
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        card.issue.id,
        "issue.triaged",
        &json!({
            "outcome": triage.outcome.name(),
            "reason": triage.reason.trim(),
            "duplicate_of": triage.duplicate_of,
            "cards": made,
        }),
    )?;
    issues::get_issue(tx, project_key, number)
}
