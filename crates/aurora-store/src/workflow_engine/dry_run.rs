//! What the action blocks of a workflow would do about an event, without doing
//! it: nothing is written. It answers for the trigger, the condition and the
//! hold label, as [`super::match_event`] does, and names what each block of the
//! chain would do. What is only known when a firing is due (limits, budgets,
//! the completion policy) is not tried.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::Principal;
use crate::automations;
use crate::events::{self, Event, EventFilter};
use crate::idea_planner;
use crate::initiatives::COMPLETED_KIND;
use crate::projects::{invalid, not_found};
use crate::workflows::{self, Branch, Definition, Draft, Link, LinkAction, Workflow};

/// What to try: a saved workflow by name, or a definition not saved, against an
/// event of the project (`event_id`) or an issue as it is now (`issue`, its
/// number; the event is taken to be the block's trigger just having happened).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub workflow: Option<String>,
    pub definition: Option<Value>,
    /// Only this block, by key; else every block that has a trigger.
    pub link: Option<String>,
    pub event_id: Option<i64>,
    pub issue: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DryRun {
    /// One for each block that has a trigger, with the blocks after it.
    pub links: Vec<BlockRun>,
    /// What holds for the workflow as a whole.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BlockRun {
    pub link: String,
    /// The event is of the kind the block triggers on.
    pub trigger_matches: bool,
    /// The block would be set off.
    pub matches: bool,
    /// What it and the blocks after it would do, in order; empty unless
    /// `matches`.
    pub actions: Vec<Planned>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Planned {
    pub block: String,
    pub action: LinkAction,
    /// The action in words, as the activity names it.
    pub words: String,
    /// The comment or the new card's title as it would be written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered: Option<String>,
    pub settle_seconds: i64,
    pub requires_confirmation: bool,
}

pub fn dry_run(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    request: Request,
) -> Result<DryRun, StoreError> {
    let project = workflows::managed(conn, actor, project_key)?;
    let (saved, definition) = match (request.workflow, request.definition) {
        (Some(name), None) => {
            let workflow = workflows::get_workflow(conn, actor, project_key, &name)?;
            let definition = workflow.definition.clone();
            (Some(workflow), definition)
        }
        (None, Some(definition)) => (None, checked(conn, actor, project_key, definition)?),
        _ => return Err(invalid("give exactly one of workflow and definition")),
    };
    let mut heads: Vec<&Link> = definition
        .links
        .iter()
        .filter(|l| l.is_block() && !l.declares() && l.after.is_none())
        .collect();
    if let Some(key) = &request.link {
        if !definition.links.iter().any(|l| &l.key == key) {
            return Err(not_found("link"));
        }
        heads.retain(|l| &l.key == key);
        if heads.is_empty() {
            return Err(invalid(format!(
                "link {key} is not an action block with a trigger of its own"
            )));
        }
    }
    let source = match (request.event_id, request.issue) {
        (Some(id), None) => {
            let found =
                events::read_events(conn, id.saturating_sub(1), Some(1), &EventFilter::default())?;
            match found.into_iter().next() {
                Some(event) if event.id == id && event.project_id == Some(project.id) => {
                    Source::Event(event)
                }
                _ => return Err(not_found("event")),
            }
        }
        (None, Some(number)) => {
            let issue: Option<i64> = conn
                .query_row(
                    "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
                    params![project.id, number],
                    |r| r.get(0),
                )
                .optional()?;
            Source::Issue(issue.ok_or_else(|| not_found("issue"))?)
        }
        _ => return Err(invalid("give exactly one of event_id and issue")),
    };

    let mut notes = match &saved {
        Some(workflow) => state_notes(conn, workflow)?,
        None => Vec::new(),
    };
    if heads.is_empty() {
        notes.push("the workflow has no action blocks".to_string());
    }
    // The engine passes over these whatever the links say.
    let ignored = match &source {
        Source::Event(event) => {
            super::ignored(conn, project.id, event)?
                || super::is_check_run(conn, event)?
                || match super::issue_of(conn, event)? {
                    Some(issue) => idea_planner::is_planning_card(conn, issue)?,
                    None => false,
                }
        }
        Source::Issue(issue) => idea_planner::is_planning_card(conn, *issue)?,
    };
    if ignored {
        notes.push("no workflow reacts to this".to_string());
    }

    let mut links = Vec::new();
    for head in heads {
        let event = match &source {
            Source::Event(event) => event.clone(),
            Source::Issue(issue) => Event {
                id: 0,
                project_id: Some(project.id),
                project: Some(project.key.clone()),
                kind: head.on.clone(),
                entity_kind: "issue".into(),
                entity_id: *issue,
                actor: None,
                payload: json!({}),
                created: 0,
            },
        };
        let sample = matches!(source, Source::Issue(_));
        let mut run = try_block(conn, &definition, head, &event, sample)?;
        if ignored {
            run.matches = false;
            run.actions.clear();
        }
        links.push(run);
    }
    Ok(DryRun { links, notes })
}

enum Source {
    Event(Event),
    Issue(i64),
}

/// A definition that would not be saved is not tried either.
fn checked(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    definition: Value,
) -> Result<Definition, StoreError> {
    let report = workflows::check_draft(conn, actor, project_key, Draft { definition })?;
    match report.definition {
        Some(definition) if report.valid => Ok(definition),
        _ => Err(invalid(
            report
                .problems
                .iter()
                .map(|p| format!("{}: {}", p.path, p.message))
                .collect::<Vec<_>>()
                .join("; "),
        )),
    }
}

fn state_notes(conn: &Connection, workflow: &Workflow) -> Result<Vec<String>, StoreError> {
    let mut notes = Vec::new();
    if !workflow.enabled {
        notes.push("the workflow is off: it reacts to nothing until turned on".to_string());
    }
    if workflow.paused.is_some() {
        notes.push("the workflow is paused: what it matches waits".to_string());
    }
    if let Some(problem) = workflows::problems_now(conn, workflow)?.first() {
        notes.push(format!(
            "it would be refused: {}: {}",
            problem.path, problem.message
        ));
    }
    Ok(notes)
}

fn try_block(
    conn: &Connection,
    definition: &Definition,
    head: &Link,
    event: &Event,
    sample: bool,
) -> Result<BlockRun, StoreError> {
    let mut notes = Vec::new();
    let mut trigger_matches = event.kind == head.on;
    if !trigger_matches {
        notes.push(format!(
            "the event is {} but the block triggers on {}",
            event.kind, head.on
        ));
    } else if sample && head.on == COMPLETED_KIND {
        trigger_matches = false;
        notes.push(format!(
            "an issue is not a completed initiative: try an event id of a {COMPLETED_KIND} event"
        ));
    } else if sample && head.on.starts_with("run.") {
        notes.push(
            "a sample issue has no run: conditions on run_agent, run_agent_id and run_outcome \
             are false; try an event id of a run event"
                .to_string(),
        );
    }
    let mut matches = trigger_matches;
    // An unreadable condition is recorded and refused when due, so it matches.
    if matches
        && matches!(
            automations::condition_holds(conn, &head.condition, event),
            Ok(false)
        )
    {
        matches = false;
        notes.push("the condition does not hold for this event".to_string());
    }
    let issue = super::issue_of(conn, event)?;
    if matches && let (Some(issue), Some(label)) = (issue, definition.hold_label) {
        let held: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM issue_label WHERE issue_id = ?1 AND label_id = ?2)",
            params![issue, label],
            |r| r.get(0),
        )?;
        if held {
            matches = false;
            notes.push("the card carries the workflow's hold label".to_string());
        }
    }
    let mut actions = Vec::new();
    if matches {
        // The title of the card a completed initiative would get.
        let mut made: Option<String> = None;
        let followers = definition.followers(&head.key);
        for link in std::iter::once(head).chain(&followers) {
            let fill = |text: &str| -> Result<String, StoreError> {
                let text = match &made {
                    Some(title) => text.replace("{issue}", "").replace("{title}", title),
                    None => text.to_string(),
                };
                automations::fill(conn, &text, &definition.name, event, None)
            };
            let rendered = match &link.action {
                LinkAction::Comment { text } => Some(fill(text)?),
                LinkAction::AskTeam { question, .. } => Some(fill(question)?),
                LinkAction::CreateCard { title, .. } => {
                    Some(fill(&title.replace("{{initiative.name}}", "{initiative}"))?)
                }
                _ => None,
            };
            if matches!(link.action, LinkAction::CreateCard { .. }) && issue.is_none() {
                made.clone_from(&rendered);
            }
            actions.push(Planned {
                block: link.key.clone(),
                action: link.action.clone(),
                words: super::describe(
                    conn,
                    &super::Body {
                        link: link.clone(),
                        node: None,
                        origin: super::Origin::default(),
                        comment_id: None,
                        created_issue: None,
                        confirmed_by: None,
                        behind: None,
                        chain: Vec::new(),
                        test: None,
                        tested: None,
                    },
                )?,
                rendered,
                settle_seconds: link.settle_millis() / 1000,
                requires_confirmation: link.requires_confirmation,
            });
        }
        let last = followers.last().unwrap_or(head);
        for chain in definition.branches(&last.key) {
            let Some(first) = chain.first() else { continue };
            let end = match first.branch {
                Some(Branch::Pass) => "passes",
                _ => "fails or is inconclusive",
            };
            notes.push(format!(
                "block {} follows if the test {end}; it is not tried",
                first.key
            ));
        }
    }
    Ok(BlockRun {
        link: head.key.clone(),
        trigger_matches,
        matches,
        actions,
        notes,
    })
}
