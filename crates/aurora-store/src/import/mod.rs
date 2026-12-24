//! Imports a [`Bundle`] into one project, in the caller's transaction.
//!
//! Objects are written through the ordinary store functions, so they get the
//! usual checks and events; `import_source` remembers what each became. Every
//! event written here carries `"origin": "imported"`, which the runner,
//! automations and webhooks ignore.

mod bundle;
mod verify;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

pub use bundle::*;
pub use verify::{Verification, VerifyCount, verify, verify_file};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::documents::{self, DocumentPatch, DocumentTarget, NewDocument};
use crate::initiatives::{self, InitiativePatch, InitiativeStatus, NewInitiative};
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, ImportedOrigin, NewColumn, Project, invalid};
use crate::{auth, comments};

/// The agent user that imported objects without a mapped author are written as.
pub const ACTOR_NAME: &str = "import";
const DEFAULT_COLOR: &str = "#888888";

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Source user name or email -> Aurora user name.
    pub users: BTreeMap<String, String>,
    /// Import into a project with this key even if its name differs.
    pub into_existing: bool,
    /// Do everything, report it, then undo it.
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Count {
    pub created: u64,
    pub updated: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub project: String,
    pub dry_run: bool,
    /// Per kind: project, column, type, label, initiative, issue, link,
    /// comment, document, document_link.
    pub counts: BTreeMap<&'static str, Count>,
    /// Source users without a mapping.
    pub unmapped_users: BTreeSet<String>,
    /// Numbers of issues whose assignee was left empty.
    pub unassigned: BTreeSet<i64>,
    /// What Aurora cannot hold, or holds only in part.
    pub not_imported: Vec<String>,
}

impl Report {
    fn count(&mut self, kind: &'static str) -> &mut Count {
        self.counts.entry(kind).or_default()
    }
}

/// Runs the import in `tx`. An error leaves nothing behind once the caller
/// rolls the transaction back, which [`crate::Store::write`] does.
pub fn import(
    tx: &Transaction<'_>,
    now: i64,
    bundle: &Bundle,
    options: &Options,
) -> Result<Report, StoreError> {
    bundle.validate()?;
    tx.execute_batch("SAVEPOINT import_run")?;
    let report = run(tx, now, bundle, options)?;
    if options.dry_run {
        tx.execute_batch("ROLLBACK TO import_run")?;
    }
    tx.execute_batch("RELEASE import_run")?;
    Ok(report)
}

/// The key under which a bundle's source ids are stored.
fn source_key(bundle: &Bundle) -> String {
    format!("{}:{}", bundle.project.key, bundle.source)
}

/// Names the object a refusal is about.
fn about<T>(what: impl std::fmt::Display, result: Result<T, StoreError>) -> Result<T, StoreError> {
    result.map_err(|err| match err {
        StoreError::Rejected(_) => invalid(format!("{what}: {err}")),
        other => other,
    })
}

struct Run<'a, 'c> {
    tx: &'a Transaction<'c>,
    now: i64,
    actor: Principal,
    options: &'a Options,
    source: String,
    project: Project,
    report: Report,
}

/// What an earlier import made of a source object.
#[derive(Clone, Copy)]
struct Known {
    id: i64,
    updated: Option<i64>,
}

impl Known {
    fn older_than(self, updated: i64) -> bool {
        self.updated.is_none_or(|seen| updated > seen)
    }
}

fn import_actor(tx: &Transaction<'_>, now: i64) -> Result<Principal, StoreError> {
    let found: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, role FROM user WHERE name = ?1 COLLATE NOCASE ORDER BY id LIMIT 1",
            [ACTOR_NAME],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let user_id = match found {
        Some((id, role)) if role == "agent" => id,
        Some(_) => {
            return Err(invalid(format!(
                "a user named {ACTOR_NAME} exists and is not an agent; rename it first"
            )));
        }
        None => auth::insert_user(tx, now, None, ACTOR_NAME, Role::Agent, None)?.id,
    };
    // Owner rights for this run only: history is replayed as it was, past
    // completion policies and author checks. The stored user stays an agent.
    Ok(Principal {
        user_id,
        role: Role::Owner,
        scope: Scope::Write,
    })
}

fn run(
    tx: &Transaction<'_>,
    now: i64,
    bundle: &Bundle,
    options: &Options,
) -> Result<Report, StoreError> {
    let _origin = ImportedOrigin::enter();
    let actor = import_actor(tx, now)?;
    let key = bundle.project.key.as_str();
    let existing: Option<String> = tx
        .query_row("SELECT name FROM project WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    let mut report = Report {
        project: key.to_string(),
        dry_run: options.dry_run,
        ..Report::default()
    };
    match existing {
        Some(name) if name != bundle.project.name.trim() && !options.into_existing => {
            return Err(invalid(format!(
                "project {key} exists with another name ({name}); pass --into-existing to \
                 import into it"
            )));
        }
        Some(_) => report.count("project").skipped += 1,
        None => {
            let columns: Vec<NewColumn> = bundle
                .columns
                .iter()
                .map(|c| NewColumn {
                    name: c.name.clone(),
                    state_type: c.state_type,
                })
                .collect();
            about(
                format!("project {key}"),
                projects::create_project(
                    tx,
                    now,
                    &actor,
                    key,
                    &bundle.project.name,
                    Some(&columns),
                ),
            )?;
            report.count("project").created += 1;
        }
    }
    let created_project = report.count("project").created == 1;
    let mut run = Run {
        tx,
        now,
        actor,
        options,
        source: source_key(bundle),
        project: projects::get_project(tx, key)?,
        report,
    };
    let columns = run.columns(bundle, created_project)?;
    let types = run.types(bundle)?;
    let labels = run.labels(bundle)?;
    let initiatives = run.initiatives(bundle)?;
    let archive = run.issues(bundle, &columns, &types, &labels, &initiatives)?;
    run.links(bundle)?;
    run.comments(bundle)?;
    run.documents(bundle, &initiatives)?;
    // Last, so that links and comments land on live issues.
    for number in archive {
        about(
            format!("issue {number}"),
            issues::archive_issue(tx, now, &run.actor, key, number),
        )?;
    }
    run.restore_issue_times(bundle)?;
    run.not_imported(bundle);
    projects::emit(
        tx,
        now,
        &run.actor,
        run.project.id,
        "project",
        run.project.id,
        "import.finished",
        &json!({ "counts": run.report.counts }),
    )?;
    Ok(run.report)
}

impl Run<'_, '_> {
    /// The earlier import of a source object, if its row is still in the project.
    fn known(&self, kind: &str, source_id: &str) -> Result<Option<Known>, StoreError> {
        let exists = match kind {
            "column" => "SELECT 1 FROM \"column\" WHERE id = s.aurora_id AND project_id = ?4",
            "type" => "SELECT 1 FROM issue_type WHERE id = s.aurora_id AND project_id = ?4",
            "label" => "SELECT 1 FROM label WHERE id = s.aurora_id AND project_id = ?4",
            "initiative" => "SELECT 1 FROM initiative WHERE id = s.aurora_id AND project_id = ?4",
            "issue" => "SELECT 1 FROM issue WHERE id = s.aurora_id AND project_id = ?4",
            "comment" => {
                "SELECT 1 FROM comment m JOIN issue i ON i.id = m.issue_id
                 WHERE m.id = s.aurora_id AND i.project_id = ?4"
            }
            "document" => "SELECT 1 FROM document WHERE id = s.aurora_id AND project_id = ?4",
            other => return Err(invalid(format!("unknown import kind {other}"))),
        };
        Ok(self
            .tx
            .query_row(
                &format!(
                    "SELECT s.aurora_id, s.source_updated FROM import_source s
                     WHERE s.source = ?1 AND s.kind = ?2 AND s.source_id = ?3
                       AND EXISTS ({exists})"
                ),
                params![self.source, kind, source_id, self.project.id],
                |r| {
                    Ok(Known {
                        id: r.get(0)?,
                        updated: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    fn remember(
        &self,
        kind: &str,
        source_id: &str,
        id: i64,
        updated: Option<i64>,
    ) -> Result<(), StoreError> {
        self.tx.execute(
            "INSERT INTO import_source
                 (source, kind, source_id, aurora_id, source_updated, imported_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (source, kind, source_id) DO UPDATE SET
                 aurora_id = ?4, source_updated = ?5, imported_at = ?6",
            params![self.source, kind, source_id, id, updated, self.now],
        )?;
        Ok(())
    }

    fn id_by_name(&self, table: &str, name: &str) -> Result<Option<i64>, StoreError> {
        Ok(self
            .tx
            .query_row(
                &format!("SELECT id FROM {table} WHERE project_id = ?1 AND name = ?2"),
                params![self.project.id, name.trim()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Columns, types and labels have no updated time: once imported they are
    /// left alone, and one with the same name is adopted.
    fn catalog(
        &mut self,
        kind: &'static str,
        table: &str,
        source_id: &str,
        name: &str,
        create: impl FnOnce(&Self) -> Result<i64, StoreError>,
    ) -> Result<i64, StoreError> {
        if let Some(known) = self.known(kind, source_id)? {
            self.report.count(kind).skipped += 1;
            return Ok(known.id);
        }
        let id = match self.id_by_name(table, name)? {
            Some(id) => {
                self.report.count(kind).skipped += 1;
                id
            }
            None => {
                let id = about(format!("{kind} {name}"), create(self))?;
                self.report.count(kind).created += 1;
                id
            }
        };
        self.remember(kind, source_id, id, None)?;
        Ok(id)
    }

    fn columns(
        &mut self,
        bundle: &Bundle,
        created_project: bool,
    ) -> Result<BTreeMap<String, i64>, StoreError> {
        let mut ids = BTreeMap::new();
        for column in &bundle.columns {
            let id = self.catalog("column", "\"column\"", &column.id, &column.name, |run| {
                Ok(projects::create_column(
                    run.tx,
                    run.now,
                    &run.actor,
                    &run.project.key,
                    &column.name,
                    column.state_type,
                )?
                .id)
            })?;
            ids.insert(column.id.clone(), id);
        }
        // They came with the new project, so they were created, not skipped.
        if created_project {
            let count = self.report.count("column");
            count.created += count.skipped;
            count.skipped = 0;
        }
        Ok(ids)
    }

    fn types(&mut self, bundle: &Bundle) -> Result<BTreeMap<String, i64>, StoreError> {
        let mut ids = BTreeMap::new();
        for kind in &bundle.types {
            let id = self.catalog("type", "issue_type", &kind.id, &kind.name, |run| {
                Ok(projects::create_issue_type(
                    run.tx,
                    run.now,
                    &run.actor,
                    &run.project.key,
                    &kind.name,
                )?
                .id)
            })?;
            ids.insert(kind.id.clone(), id);
        }
        Ok(ids)
    }

    fn labels(&mut self, bundle: &Bundle) -> Result<BTreeMap<String, i64>, StoreError> {
        let mut ids = BTreeMap::new();
        for label in &bundle.labels {
            let id = self.catalog("label", "label", &label.id, &label.name, |run| {
                Ok(projects::create_label(
                    run.tx,
                    run.now,
                    &run.actor,
                    &run.project.key,
                    &label.name,
                    label.color.as_deref().unwrap_or(DEFAULT_COLOR),
                )?
                .id)
            })?;
            ids.insert(label.id.clone(), id);
        }
        Ok(ids)
    }

    fn initiatives(&mut self, bundle: &Bundle) -> Result<BTreeMap<String, i64>, StoreError> {
        let mut ids = BTreeMap::new();
        for item in &bundle.initiatives {
            let what = format!("initiative {}", item.name);
            let known = self.known("initiative", &item.id)?;
            let id = match known {
                Some(known) if !known.older_than(item.updated) => {
                    self.report.count("initiative").skipped += 1;
                    ids.insert(item.id.clone(), known.id);
                    continue;
                }
                Some(known) => {
                    // The status of an idea follows its stage, not the source.
                    let status = match crate::ideas::of_initiative(self.tx, known.id)? {
                        Some(_) => None,
                        None => Some(item.status.unwrap_or(InitiativeStatus::Planned)),
                    };
                    let patch = InitiativePatch {
                        name: Some(item.name.clone()),
                        description: Some(item.description.clone()),
                        status,
                        target_date: Some(item.target_date.clone()),
                    };
                    about(
                        &what,
                        initiatives::update_initiative(
                            self.tx,
                            self.now,
                            &self.actor,
                            &self.project.key,
                            known.id,
                            patch,
                        ),
                    )?;
                    self.report.count("initiative").updated += 1;
                    known.id
                }
                None => {
                    // One of that name is adopted, like a column or a label.
                    if let Some(id) = self.id_by_name("initiative", &item.name)? {
                        self.report.count("initiative").skipped += 1;
                        self.remember("initiative", &item.id, id, Some(item.updated))?;
                        ids.insert(item.id.clone(), id);
                        continue;
                    }
                    let new = NewInitiative {
                        name: item.name.clone(),
                        description: item.description.clone(),
                        status: item.status,
                        target_date: item.target_date.clone(),
                    };
                    about(
                        &what,
                        initiatives::create_initiative(
                            self.tx,
                            self.now,
                            &self.actor,
                            &self.project.key,
                            new,
                        ),
                    )?;
                    self.report.count("initiative").created += 1;
                    self.id_by_name("initiative", &item.name)?
                        .ok_or_else(|| invalid(format!("{what} was not stored")))?
                }
            };
            self.tx.execute(
                "UPDATE initiative SET created = ?1, updated = ?2 WHERE id = ?3",
                params![item.created, item.updated, id],
            )?;
            self.remember("initiative", &item.id, id, Some(item.updated))?;
            ids.insert(item.id.clone(), id);
        }
        Ok(ids)
    }

    /// The Aurora user a source user is mapped to.
    fn user(&mut self, name: &str) -> Result<Option<i64>, StoreError> {
        let Some(target) = self.options.users.get(name) else {
            self.report.unmapped_users.insert(name.to_string());
            return Ok(None);
        };
        let id = self
            .tx
            .query_row(
                "SELECT id FROM user WHERE name = ?1 COLLATE NOCASE ORDER BY id LIMIT 1",
                [target],
                |r| r.get(0),
            )
            .optional()?;
        id.map(Some).ok_or_else(|| {
            invalid(format!(
                "the user map sends {name} to {target}, which is not an Aurora user"
            ))
        })
    }

    /// Returns the numbers of the issues still to be archived, children first.
    fn issues(
        &mut self,
        bundle: &Bundle,
        columns: &BTreeMap<String, i64>,
        types: &BTreeMap<String, i64>,
        labels: &BTreeMap<String, i64>,
        initiative_ids: &BTreeMap<String, i64>,
    ) -> Result<Vec<i64>, StoreError> {
        let key = self.project.key.clone();
        let depth = depths(
            "issue",
            &bundle.issues.iter().map(|i| (i.number, i.parent)).collect(),
        )?;
        let mut ordered: Vec<&BundleIssue> = bundle.issues.iter().collect();
        ordered.sort_by_key(|i| (depth.get(&i.number).copied(), i.number));

        let next_before: i64 = self.tx.query_row(
            "SELECT next_issue_number FROM project WHERE id = ?1",
            [self.project.id],
            |r| r.get(0),
        )?;
        let mut parents = Vec::new();
        let mut archive = Vec::new();
        for issue in ordered {
            let what = format!("issue {}", issue.number);
            let known = self.known("issue", &issue.id)?;
            if let Some(known) = known
                && !known.older_than(issue.updated)
            {
                self.report.count("issue").skipped += 1;
                continue;
            }
            let assignee = match &issue.assignee {
                Some(name) => {
                    let id = self.user(name)?;
                    if id.is_none() {
                        self.report.unassigned.insert(issue.number);
                    }
                    id.map(Some)
                }
                None => Some(None),
            };
            // The references were checked by `Bundle::validate`.
            let column = columns.get(&issue.column).copied().unwrap_or_default();
            let type_id = types.get(&issue.issue_type).copied().unwrap_or_default();
            let label_ids: Vec<i64> = issue
                .labels
                .iter()
                .filter_map(|l| labels.get(l).copied())
                .collect();
            let initiative = issue
                .initiative
                .as_ref()
                .and_then(|i| initiative_ids.get(i).copied());
            let id = match known {
                Some(known) => {
                    let (number, archived, current_column): (i64, bool, i64) = self.tx.query_row(
                        "SELECT number, archived, column_id FROM issue WHERE id = ?1",
                        [known.id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                    if number != issue.number {
                        return Err(invalid(format!(
                            "{what} was imported earlier as number {number}"
                        )));
                    }
                    if archived {
                        about(
                            &what,
                            issues::unarchive_issue(self.tx, self.now, &self.actor, &key, number),
                        )?;
                    }
                    let patch = IssuePatch {
                        title: Some(issue.title.clone()),
                        description: Some(Some(issue.description.clone())),
                        type_id: Some(type_id),
                        assignee_id: assignee,
                        initiative: Some(initiative),
                        priority: Some(issue.priority),
                        labels: Some(label_ids),
                        ..IssuePatch::default()
                    };
                    about(
                        &what,
                        issues::update_issue(self.tx, self.now, &self.actor, &key, number, patch),
                    )?;
                    if current_column != column {
                        let target = MoveTarget {
                            column_id: column,
                            ..MoveTarget::default()
                        };
                        about(
                            &what,
                            issues::move_issue(
                                self.tx,
                                self.now,
                                &self.actor,
                                &key,
                                number,
                                target,
                            ),
                        )?;
                    }
                    self.report.count("issue").updated += 1;
                    known.id
                }
                None => {
                    let taken: bool = self.tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM issue
                                        WHERE project_id = ?1 AND number = ?2)",
                        [self.project.id, issue.number],
                        |r| r.get(0),
                    )?;
                    if taken {
                        return Err(invalid(format!(
                            "{key}-{} already exists and did not come from this source",
                            issue.number
                        )));
                    }
                    // `create_issue` takes the next number, so point it at ours.
                    self.tx.execute(
                        "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
                        [issue.number, self.project.id],
                    )?;
                    let new = NewIssue {
                        title: issue.title.clone(),
                        description: Some(issue.description.clone()),
                        type_id: Some(type_id),
                        column_id: Some(column),
                        assignee_id: assignee.flatten(),
                        context_id: None,
                        parent: None,
                        initiative,
                        priority: issue.priority,
                        labels: label_ids,
                    };
                    let made = about(
                        &what,
                        issues::create_issue(self.tx, self.now, &self.actor, &key, new),
                    )?;
                    self.report.count("issue").created += 1;
                    made.issue.id
                }
            };
            self.remember("issue", &issue.id, id, Some(issue.updated))?;
            parents.push((issue.number, issue.parent, known.is_some()));
            if issue.archived {
                archive.push(issue.number);
            }
        }
        let max = bundle.issues.iter().map(|i| i.number).max().unwrap_or(0);
        self.tx.execute(
            "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
            [next_before.max(max + 1), self.project.id],
        )?;
        // After every issue exists, whatever order the numbers are in.
        for (number, parent, existed) in parents {
            if parent.is_none() && !existed {
                continue;
            }
            let patch = IssuePatch {
                parent: Some(parent),
                ..IssuePatch::default()
            };
            about(
                format!("issue {number}"),
                issues::update_issue(self.tx, self.now, &self.actor, &key, number, patch),
            )?;
        }
        archive.reverse();
        Ok(archive)
    }

    /// The writes above stamp "now"; put the source's times back on every issue
    /// this run wrote.
    fn restore_issue_times(&self, bundle: &Bundle) -> Result<(), StoreError> {
        for issue in &bundle.issues {
            self.tx.execute(
                "UPDATE issue SET created = ?1, updated = ?2 WHERE id IN
                     (SELECT aurora_id FROM import_source
                      WHERE source = ?3 AND kind = 'issue' AND source_id = ?4
                        AND imported_at = ?5)",
                params![
                    issue.created,
                    issue.updated,
                    self.source,
                    issue.id,
                    self.now
                ],
            )?;
        }
        Ok(())
    }

    fn links(&mut self, bundle: &Bundle) -> Result<(), StoreError> {
        let key = self.project.key.clone();
        for link in &bundle.links {
            if verify::link_id(self.tx, self.project.id, link)?.is_some() {
                self.report.count("link").skipped += 1;
                continue;
            }
            let name = match link.kind {
                LinkKind::Blocks => "blocks",
                LinkKind::Relates => "relates",
                LinkKind::Duplicates => "duplicates",
            };
            let what = format!("link {} {name} {}", link.from, link.to);
            match links::add_link(
                self.tx,
                self.now,
                &self.actor,
                &key,
                link.from,
                link.to,
                link.kind,
            ) {
                Ok(_) => self.report.count("link").created += 1,
                // A cycle of blockers: Aurora refuses it before writing.
                Err(StoreError::Rejected(why)) => {
                    self.report.count("link").skipped += 1;
                    self.report.not_imported.push(format!("{what}: {why}"));
                    continue;
                }
                Err(other) => return Err(other),
            }
            let id = verify::link_id(self.tx, self.project.id, link)?
                .ok_or_else(|| invalid(format!("{what} was not stored")))?;
            self.remember(
                "link",
                &format!("{name}:{}:{}", link.from, link.to),
                id,
                None,
            )?;
        }
        Ok(())
    }

    fn comments(&mut self, bundle: &Bundle) -> Result<(), StoreError> {
        let key = self.project.key.clone();
        let parents: BTreeMap<&str, Option<&str>> = bundle
            .comments
            .iter()
            .map(|c| (c.id.as_str(), c.reply_to.as_deref()))
            .collect();
        let depth = depths("comment", &parents)?;
        let mut ordered: Vec<&BundleComment> = bundle.comments.iter().collect();
        ordered.sort_by_key(|c| (depth.get(c.id.as_str()).copied(), c.created));
        let mut ids: BTreeMap<&str, i64> = BTreeMap::new();
        for comment in ordered {
            let what = format!("comment {}", comment.id);
            let updated = comment.updated.unwrap_or(comment.created);
            let known = self.known("comment", &comment.id)?;
            if let Some(known) = known
                && !known.older_than(updated)
            {
                ids.insert(&comment.id, known.id);
                self.report.count("comment").skipped += 1;
                continue;
            }
            let author = self.user(&comment.author)?;
            let mut body = match author {
                Some(_) => comment.body.trim().to_string(),
                None => format!("[imported] {}:\n{}", comment.author, comment.body.trim()),
            };
            if body.is_empty() {
                body = "(empty)".into();
            }
            if body.chars().count() > comments::MAX_BODY_CHARS {
                body = body.chars().take(comments::MAX_BODY_CHARS).collect();
                self.report.not_imported.push(format!(
                    "{what}: cut to {} characters",
                    comments::MAX_BODY_CHARS
                ));
            }
            let id = match known {
                Some(known) => {
                    about(
                        &what,
                        comments::edit_comment(
                            self.tx,
                            self.now,
                            &self.actor,
                            &key,
                            known.id,
                            &body,
                        ),
                    )?;
                    self.report.count("comment").updated += 1;
                    known.id
                }
                None => {
                    // Aurora nests replies one level: hang deeper ones on the top.
                    let mut top = comment.reply_to.as_deref();
                    while let Some(Some(above)) = top.and_then(|id| parents.get(id)) {
                        top = Some(above);
                    }
                    if top != comment.reply_to.as_deref() {
                        self.report
                            .not_imported
                            .push(format!("{what}: nested reply moved under the top comment"));
                    }
                    let writer = match author {
                        Some(user_id) => Principal {
                            user_id,
                            ..self.actor
                        },
                        None => self.actor,
                    };
                    let new = comments::NewComment {
                        body,
                        parent: top.and_then(|id| ids.get(id).copied()),
                    };
                    let made = about(
                        &what,
                        comments::add_comment(self.tx, self.now, &writer, &key, comment.issue, new),
                    )?;
                    self.report.count("comment").created += 1;
                    made.id
                }
            };
            self.tx.execute(
                "UPDATE comment SET created = ?1, edited = ?2 WHERE id = ?3",
                params![comment.created, comment.updated, id],
            )?;
            self.remember("comment", &comment.id, id, Some(updated))?;
            ids.insert(&comment.id, id);
        }
        Ok(())
    }

    fn documents(
        &mut self,
        bundle: &Bundle,
        initiative_ids: &BTreeMap<String, i64>,
    ) -> Result<(), StoreError> {
        let key = self.project.key.clone();
        let depth = depths(
            "document",
            &bundle
                .documents
                .iter()
                .map(|d| (d.id.as_str(), d.parent.as_deref()))
                .collect(),
        )?;
        let mut ordered: Vec<&BundleDocument> = bundle.documents.iter().collect();
        ordered.sort_by_key(|d| (depth.get(d.id.as_str()).copied(), d.created));
        let mut ids: BTreeMap<&str, i64> = BTreeMap::new();
        for document in ordered {
            let what = format!("document {}", document.id);
            let known = self.known("document", &document.id)?;
            if let Some(known) = known
                && !known.older_than(document.updated)
            {
                ids.insert(&document.id, known.id);
                self.report.count("document").skipped += 1;
                continue;
            }
            let parent = document.parent.as_deref().and_then(|p| ids.get(p).copied());
            let id = match known {
                Some(known) => {
                    let patch = DocumentPatch {
                        title: Some(document.title.clone()),
                        body: Some(document.markdown.clone()),
                        parent: Some(parent),
                        base_revision: None,
                    };
                    about(
                        &what,
                        documents::update_document(
                            self.tx,
                            self.now,
                            &self.actor,
                            &key,
                            known.id,
                            patch,
                        ),
                    )?;
                    self.report.count("document").updated += 1;
                    known.id
                }
                None => {
                    let new = NewDocument {
                        title: document.title.clone(),
                        body: Some(document.markdown.clone()),
                        parent,
                    };
                    about(
                        &what,
                        documents::create_document(self.tx, self.now, &self.actor, &key, new),
                    )?;
                    self.report.count("document").created += 1;
                    // The single writer makes the newest row ours.
                    self.tx
                        .query_row("SELECT MAX(id) FROM document", [], |r| r.get(0))?
                }
            };
            self.tx.execute(
                "UPDATE document SET created = ?1, updated = ?2 WHERE id = ?3",
                params![document.created, document.updated, id],
            )?;
            self.remember("document", &document.id, id, Some(document.updated))?;
            ids.insert(&document.id, id);

            let issues = document.issues.iter().map(|n| DocumentTarget::Issue(*n));
            let linked = document
                .initiatives
                .iter()
                .filter_map(|i| initiative_ids.get(i))
                .map(|i| DocumentTarget::Initiative(*i));
            for target in issues.chain(linked) {
                if verify::document_linked(self.tx, self.project.id, id, target)? {
                    self.report.count("document_link").skipped += 1;
                    continue;
                }
                about(
                    &what,
                    documents::add_link(self.tx, self.now, &self.actor, &key, id, target),
                )?;
                self.report.count("document_link").created += 1;
            }
        }
        Ok(())
    }

    fn not_imported(&mut self, bundle: &Bundle) {
        let issues =
            |has: fn(&BundleIssue) -> bool| bundle.issues.iter().filter(|i| has(i)).count();
        let described = bundle
            .project
            .description
            .as_ref()
            .is_some_and(|d| !d.is_empty());
        let counted = [
            (usize::from(described), "project description"),
            (
                bundle
                    .columns
                    .iter()
                    .filter(|c| c.wip_limit.is_some())
                    .count(),
                "column WIP limits",
            ),
            (
                bundle.labels.iter().filter(|l| l.group.is_some()).count(),
                "label group memberships",
            ),
            (issues(|i| i.start_date.is_some()), "issue start dates"),
            (issues(|i| i.due_date.is_some()), "issue due dates"),
            (
                issues(|i| i.estimate_points.is_some() || i.estimate_minutes.is_some()),
                "issue estimates",
            ),
            (
                bundle.attachments.len(),
                "attachments (metadata only; no file is downloaded or stored)",
            ),
        ];
        for (count, what) in counted {
            if count > 0 {
                self.report.not_imported.push(format!("{what}: {count}"));
            }
        }
    }
}
