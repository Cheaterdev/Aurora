//! What a planner finds out before it proposes a breakdown, and the existing
//! work a proposal looks like repeating.
//!
//! A **discovery report** is written on an idea once per version, by whoever
//! may plan it (see [`crate::idea_planner`]), and never changed: a new version
//! of the idea needs a new report. Every reader of the project can read them.
//!
//! **Duplicates** are found when a proposal is made, without any judgement: a
//! new task whose title is the same as, or shares most of its words with, the
//! title of a card of the project, and an idea whose initiative would repeat the
//! name of an existing initiative. They are stored on the proposal for the
//! person who decides; they do not fail its check.
//!
//! # Events
//!
//! Entity kind `idea`: `idea.discovery_recorded` `{number, version,
//! discovery_id, size}`.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::idea_planner;
use crate::idea_planning::{Breakdown, Size};
use crate::ideas::{self, Idea, Stage};
use crate::projects::{self, Project, conflict, invalid};

/// At most this many characters in `existing` or `feasibility`.
pub const MAX_TEXT_CHARS: usize = 20_000;
/// At most this many entries in each list of a report.
pub const MAX_ITEMS: usize = 30;
/// At most this many characters in one entry of a list.
pub const MAX_ITEM_CHARS: usize = 2_000;
/// At most this many matches are kept for one task, or for the initiative.
pub const MAX_MATCHES: usize = 5;

/// What a planner found out about an idea before breaking it down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Related functionality that already exists, and where.
    pub existing: String,
    /// Whether and how the idea can be built.
    pub feasibility: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub alternatives: Vec<String>,
    #[serde(default)]
    pub risks: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    /// The rough size of the whole idea.
    pub size: Size,
}

/// A stored report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Discovery {
    pub id: i64,
    /// The version of the idea the report is about.
    pub idea_version: i64,
    #[serde(flatten)]
    pub report: Report,
    pub created: i64,
    pub created_by: i64,
}

fn check_text(what: &str, text: &str, max: usize) -> Result<(), StoreError> {
    if !text.trim().is_empty() && text.chars().count() <= max {
        Ok(())
    } else {
        Err(invalid(format!(
            "{what} must be 1-{max} characters and not blank"
        )))
    }
}

fn check_report(report: &Report) -> Result<(), StoreError> {
    check_text("existing", &report.existing, MAX_TEXT_CHARS)?;
    check_text("feasibility", &report.feasibility, MAX_TEXT_CHARS)?;
    let lists = [
        ("dependencies", &report.dependencies),
        ("alternatives", &report.alternatives),
        ("risks", &report.risks),
        ("open_questions", &report.open_questions),
    ];
    for (what, list) in lists {
        if list.len() > MAX_ITEMS {
            return Err(invalid(format!("{what} has more than {MAX_ITEMS} entries")));
        }
        for entry in list {
            check_text(&format!("an entry of {what}"), entry, MAX_ITEM_CHARS)?;
        }
    }
    Ok(())
}

/// Stores the discovery report of the version of the idea the planner read.
/// Refused when that version already has one, when the idea changed, or when
/// it does not wait for planning.
#[allow(clippy::too_many_arguments)]
pub fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run: Option<i64>,
    project_key: &str,
    number: i64,
    version: i64,
    report: Report,
) -> Result<Discovery, StoreError> {
    idea_planner::check_planner(tx, actor, run, project_key, number)?;
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    if !matches!(
        idea.stage,
        Stage::Approved | Stage::Planning | Stage::NeedsAnswers
    ) {
        return Err(conflict(format!(
            "a discovery report cannot be written while the idea is in the stage {}",
            idea.stage.as_str()
        )));
    }
    if version != idea.version {
        return Err(conflict(format!(
            "the idea is at version {}, not {version}",
            idea.version
        )));
    }
    if idea.stage == Stage::Approved && idea.approved_version != Some(idea.version) {
        return Err(conflict("the idea was edited after it was approved"));
    }
    check_report(&report)?;
    if of_version(tx, idea.id, version)?.is_some() {
        return Err(conflict(format!(
            "version {version} of the idea already has its discovery report"
        )));
    }
    tx.execute(
        "INSERT INTO idea_discovery (idea_id, idea_version, report_json, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            idea.id,
            version,
            serde_json::to_string(&report)?,
            now,
            actor.user_id
        ],
    )?;
    let id = tx.last_insert_rowid();
    projects::emit(
        tx,
        now,
        actor,
        project.id,
        "idea",
        idea.id,
        "idea.discovery_recorded",
        &json!({ "number": number, "version": version, "discovery_id": id, "size": report.size }),
    )?;
    of_version(tx, idea.id, version)?.ok_or_else(|| projects::not_found("discovery report"))
}

const SELECT: &str =
    "SELECT id, idea_version, report_json, created, created_by FROM idea_discovery";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Discovery, String)> {
    let discovery = Discovery {
        id: r.get(0)?,
        idea_version: r.get(1)?,
        report: Report {
            existing: String::new(),
            feasibility: String::new(),
            dependencies: Vec::new(),
            alternatives: Vec::new(),
            risks: Vec::new(),
            open_questions: Vec::new(),
            size: Size::Small,
        },
        created: r.get(3)?,
        created_by: r.get(4)?,
    };
    Ok((discovery, r.get(2)?))
}

fn parsed((mut discovery, json): (Discovery, String)) -> Result<Discovery, StoreError> {
    discovery.report = serde_json::from_str(&json)?;
    Ok(discovery)
}

fn of_version(
    conn: &Connection,
    idea_id: i64,
    version: i64,
) -> Result<Option<Discovery>, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE idea_id = ?1 AND idea_version = ?2"),
        [idea_id, version],
        row,
    )
    .optional()?
    .map(parsed)
    .transpose()
}

/// Every discovery report of the idea, the newest version first.
pub fn list(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<Discovery>, StoreError> {
    let (_, idea) = ideas::resolve(conn, project_key, number)?;
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE idea_id = ?1 ORDER BY idea_version DESC"
    ))?;
    let rows = stmt
        .query_map([idea.id], row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(parsed).collect()
}

/// The report of the idea's current version, if it has one.
pub fn current(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Option<Discovery>, StoreError> {
    let (_, idea) = ideas::resolve(conn, project_key, number)?;
    of_version(conn, idea.id, idea.version)
}

/// What a duplicate repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKind {
    Card,
    Initiative,
}

/// How the titles matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Match {
    /// The same words in the same order, ignoring case and punctuation.
    SameTitle,
    /// At least two significant words in common, and at least half of all the
    /// significant words of both.
    SimilarTitle,
}

/// Existing work a proposal looks like repeating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Duplicate {
    /// The key of the task, or none for the initiative the idea would get.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub kind: DuplicateKind,
    /// `KEY-n` for a card, the name for an initiative.
    pub target: String,
    /// The card's number or the initiative's id.
    pub id: i64,
    pub title: String,
    /// The state type of the card's column, or the initiative's status.
    pub state: String,
    #[serde(rename = "match")]
    pub matched: Match,
    /// The significant words both titles have, for a similar title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<String>,
}

const STOP_WORDS: &[&str] = &[
    "and", "the", "for", "with", "from", "into", "onto", "that", "this", "its", "are", "not",
    "but", "all", "any", "per", "via", "when", "then", "than", "add", "make", "use",
];

fn words(title: &str) -> Vec<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn significant(words: &[String]) -> BTreeSet<&str> {
    words
        .iter()
        .map(String::as_str)
        .filter(|w| w.chars().count() >= 3 && !STOP_WORDS.contains(w))
        .collect()
}

/// How `a` and `b` match, with the words they share when they are similar.
fn compare(a: &[String], b: &[String]) -> Option<(Match, Vec<String>)> {
    if !a.is_empty() && a == b {
        return Some((Match::SameTitle, Vec::new()));
    }
    let (left, right) = (significant(a), significant(b));
    let shared: Vec<String> = left.intersection(&right).map(|w| w.to_string()).collect();
    let all = left.union(&right).count();
    if shared.len() >= 2 && shared.len() * 2 >= all {
        Some((Match::SimilarTitle, shared))
    } else {
        None
    }
}

struct Candidate {
    kind: DuplicateKind,
    target: String,
    id: i64,
    title: String,
    state: String,
    words: Vec<String>,
}

fn best(task: Option<&str>, title: &str, candidates: &[Candidate]) -> Vec<Duplicate> {
    let wanted = words(title);
    let mut found: Vec<Duplicate> = candidates
        .iter()
        .filter_map(|c| {
            let (matched, shared) = compare(&wanted, &c.words)?;
            Some(Duplicate {
                task: task.map(str::to_string),
                kind: c.kind,
                target: c.target.clone(),
                id: c.id,
                title: c.title.clone(),
                state: c.state.clone(),
                matched,
                shared,
            })
        })
        .collect();
    found.sort_by(|a, b| {
        (a.matched, std::cmp::Reverse(a.shared.len()), a.id).cmp(&(
            b.matched,
            std::cmp::Reverse(b.shared.len()),
            b.id,
        ))
    });
    found.truncate(MAX_MATCHES);
    found
}

/// The cards of the project that are not the idea's own and not planning
/// cards, archived ones left out.
fn cards(conn: &Connection, project: &Project, idea: &Idea) -> Result<Vec<Candidate>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, i.title, c.state_type FROM issue i
         JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND i.archived = 0
           AND NOT EXISTS (SELECT 1 FROM idea_card ic WHERE ic.issue_id = i.id AND ic.idea_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM idea_planner_card pc WHERE pc.issue_id = i.id)
         ORDER BY i.number",
    )?;
    let found = stmt
        .query_map(params![project.id, idea.id], |r| {
            let number: i64 = r.get(0)?;
            let title: String = r.get(1)?;
            Ok(Candidate {
                kind: DuplicateKind::Card,
                target: format!("{}-{number}", project.key),
                id: number,
                words: words(&title),
                title,
                state: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(found)
}

/// The initiatives of the project that could be doing the work already: those
/// that are no idea, and those of other ideas that have been delivered.
fn initiatives(
    conn: &Connection,
    project: &Project,
    idea: &Idea,
) -> Result<Vec<Candidate>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT n.id, n.name, n.stage FROM initiative n
         WHERE n.project_id = ?1
           AND n.id NOT IN (SELECT initiative_id FROM idea_record r
                            WHERE r.id = ?2 OR NOT EXISTS (
                                SELECT 1 FROM idea_proposal p
                                WHERE p.idea_id = r.id AND p.initiative_id IS NOT NULL))
         ORDER BY n.id",
    )?;
    let found = stmt
        .query_map(params![project.id, idea.id], |r| {
            let name: String = r.get(1)?;
            Ok(Candidate {
                kind: DuplicateKind::Initiative,
                target: name.clone(),
                id: r.get(0)?,
                words: words(&name),
                title: name,
                state: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(found)
}

/// The existing cards the new tasks of `breakdown` look like repeating, and the
/// initiatives the idea's own would, in breakdown order. Changes nothing.
pub(crate) fn duplicates(
    conn: &Connection,
    project: &Project,
    idea: &Idea,
    breakdown: &Breakdown,
) -> Result<Vec<Duplicate>, StoreError> {
    let mut found = Vec::new();
    let made_before: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM idea_proposal
             WHERE idea_id = ?1 AND initiative_id IS NOT NULL)",
        [idea.id],
        |r| r.get(0),
    )?;
    if !made_before {
        found.extend(best(None, &idea.title, &initiatives(conn, project, idea)?));
    }
    let cards = cards(conn, project, idea)?;
    for task in &breakdown.tasks {
        found.extend(best(Some(&task.key), &task.title, &cards));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str) -> Vec<String> {
        words(text)
    }

    #[test]
    fn titles_match_by_their_words() {
        let same = compare(&w("Export to CSV"), &w("export  to csv!"));
        assert_eq!(same, Some((Match::SameTitle, Vec::new())));
        let similar = compare(&w("Export cards as CSV"), &w("CSV export of cards"));
        assert_eq!(
            similar,
            Some((
                Match::SimilarTitle,
                vec!["cards".into(), "csv".into(), "export".into()]
            ))
        );
        // One shared word is not enough, nor is a minority of the words.
        assert_eq!(compare(&w("Export cards"), &w("Import cards")), None);
        assert_eq!(
            compare(
                &w("Export cards"),
                &w("Export cards with labels, comments, links and history")
            ),
            None
        );
        // Stop words and short words do not count.
        assert_eq!(compare(&w("Add the UI"), &w("Make the UI")), None);
        assert_eq!(compare(&w(""), &w("")), None);
    }
}
