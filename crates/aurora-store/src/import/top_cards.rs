//! A source's initiatives become top cards: the initiative's issues are their
//! subtasks and its documents are linked to them.

use super::*;
use crate::issues::{MAX_DEPTH, MAX_DESCRIPTION_CHARS};
use crate::projects::StateType;

const KIND: &str = "top_card";

/// Top cards made by an import are numbered from here, so that they never take
/// the number of an issue the source creates later.
pub(crate) const FIRST_NUMBER: i64 = 100_000;

impl Run<'_, '_> {
    /// Returns each initiative's card number, by the source's id.
    pub(super) fn top_cards(
        &mut self,
        bundle: &Bundle,
        types: &BTreeMap<String, i64>,
    ) -> Result<BTreeMap<String, i64>, StoreError> {
        let key = self.project.key.clone();
        let next_before: i64 = self.tx.query_row(
            "SELECT next_issue_number FROM project WHERE id = ?1",
            [self.project.id],
            |r| r.get(0),
        )?;
        let mut numbers = BTreeMap::new();
        let mut cut = 0;
        for item in &bundle.initiatives {
            let what = format!("initiative {}", item.name);
            let mut text = item.description.clone().unwrap_or_default();
            if let Some(date) = &item.target_date {
                text.push_str(&format!("\n\nTarget date: {date}"));
            }
            if item.status == Some(InitiativeStatus::Paused) {
                text.push_str("\n\nThis was paused.");
            }
            let mut text = text.trim().to_string();
            if let Some((end, _)) = text.char_indices().nth(MAX_DESCRIPTION_CHARS) {
                text.truncate(end);
                cut += 1;
            }
            let id = match self.top_card(&item.id)? {
                Some(known) if !known.older_than(item.updated) => {
                    self.report.count(KIND).skipped += 1;
                    known.id
                }
                Some(known) => {
                    let (number, archived): (i64, bool) = self.tx.query_row(
                        "SELECT number, archived FROM issue WHERE id = ?1",
                        [known.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    if archived {
                        self.report.count(KIND).skipped += 1;
                    } else {
                        // Its column follows its subtasks, so it is not moved.
                        let patch = IssuePatch {
                            title: Some(item.name.clone()),
                            description: Some(Some(text)),
                            ..IssuePatch::default()
                        };
                        about(
                            &what,
                            issues::update_issue(
                                self.tx,
                                self.now,
                                &self.actor,
                                &key,
                                number,
                                patch,
                            ),
                        )?;
                        self.report.count(KIND).updated += 1;
                        self.restore_card_times(known.id, item)?;
                    }
                    known.id
                }
                None => {
                    let number: i64 = self.tx.query_row(
                        "SELECT COALESCE(MAX(number), ?2 - 1) + 1 FROM issue
                         WHERE project_id = ?1 AND number >= ?2",
                        [self.project.id, FIRST_NUMBER],
                        |r| r.get(0),
                    )?;
                    // `create_issue` takes the next number, so point it at ours.
                    self.tx.execute(
                        "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
                        [number, self.project.id],
                    )?;
                    let type_id = self.card_type(types)?;
                    let new = NewIssue {
                        title: item.name.clone(),
                        description: Some(text),
                        type_id: Some(type_id),
                        column_id: Some(self.card_column(item.status)?),
                        assignee_id: None,
                        context_id: None,
                        parent: None,
                        initiative: None,
                        priority: None,
                        labels: Vec::new(),
                    };
                    let made = about(
                        &what,
                        issues::create_issue(self.tx, self.now, &self.actor, &key, new),
                    )?;
                    self.report.count(KIND).created += 1;
                    self.restore_card_times(made.issue.id, item)?;
                    made.issue.id
                }
            };
            self.remember(KIND, &item.id, id, Some(item.updated))?;
            let number =
                self.tx
                    .query_row("SELECT number FROM issue WHERE id = ?1", [id], |r| r.get(0))?;
            numbers.insert(item.id.clone(), number);
        }
        self.tx.execute(
            "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
            [next_before, self.project.id],
        )?;
        if cut > 0 {
            self.report
                .not_imported
                .push(format!("initiative descriptions cut to fit a card: {cut}"));
        }
        Ok(numbers)
    }

    /// The card an earlier import or the upgrade made of this initiative.
    fn top_card(&self, source_id: &str) -> Result<Option<Known>, StoreError> {
        if let Some(known) = self.known(KIND, source_id)? {
            return Ok(Some(known));
        }
        Ok(self
            .tx
            .query_row(
                "SELECT c.issue_id, s.source_updated FROM import_source s
                 JOIN initiative_card c ON c.initiative_id = s.aurora_id
                 JOIN issue i ON i.id = c.issue_id
                 WHERE s.source = ?1 AND s.kind = 'initiative' AND s.source_id = ?2
                   AND i.project_id = ?3",
                params![self.source, source_id, self.project.id],
                |r| {
                    Ok(Known {
                        id: r.get(0)?,
                        updated: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    fn card_type(&self, types: &BTreeMap<String, i64>) -> Result<i64, StoreError> {
        let first = self
            .tx
            .query_row(
                "SELECT id FROM issue_type WHERE project_id = ?1 ORDER BY id LIMIT 1",
                [self.project.id],
                |r| r.get(0),
            )
            .optional()?;
        first
            .or_else(|| types.values().next().copied())
            .ok_or_else(|| invalid("an initiative needs an issue type for its card"))
    }

    fn card_column(&self, status: Option<InitiativeStatus>) -> Result<i64, StoreError> {
        let wanted = match status {
            Some(InitiativeStatus::Active) => StateType::Started,
            Some(InitiativeStatus::Completed) => StateType::Completed,
            Some(InitiativeStatus::Canceled) => StateType::Canceled,
            _ => StateType::Backlog,
        };
        let columns = projects::list_columns(self.tx, &self.project.key)?;
        [wanted, StateType::Backlog, StateType::Unstarted]
            .iter()
            .find_map(|state| columns.iter().find(|c| c.state_type == *state))
            .or_else(|| columns.first())
            .map(|c| c.id)
            .ok_or_else(|| invalid("an initiative needs a column for its card"))
    }

    fn restore_card_times(&self, id: i64, item: &BundleInitiative) -> Result<(), StoreError> {
        self.tx.execute(
            "UPDATE issue SET created = ?1, updated = ?2 WHERE id = ?3",
            params![item.created, item.updated, id],
        )?;
        Ok(())
    }
}

/// The issues with no parent whose own subtasks leave room for a card above.
pub(super) fn may_go_under_a_card(issues: &[BundleIssue]) -> BTreeSet<i64> {
    let parents: BTreeMap<i64, Option<i64>> = issues.iter().map(|i| (i.number, i.parent)).collect();
    let mut too_deep = BTreeSet::new();
    for issue in issues {
        let (mut top, mut levels) = (issue.number, 1);
        while let Some(Some(parent)) = parents.get(&top) {
            (top, levels) = (*parent, levels + 1);
        }
        if levels >= MAX_DEPTH {
            too_deep.insert(top);
        }
    }
    issues
        .iter()
        .filter(|i| i.parent.is_none() && !too_deep.contains(&i.number))
        .map(|i| i.number)
        .collect()
}
