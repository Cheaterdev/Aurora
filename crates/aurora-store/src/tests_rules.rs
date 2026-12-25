//! Sets up what validation rules used to say, through the conversion the
//! upgrade runs, so tests of resolving and queuing state it in a few words.

use rusqlite::{OptionalExtension, Transaction, params};

use crate::auth::Principal;
use crate::projects::get_project;
use crate::validation_policy::Rule;
use crate::workflows::validation_switch::{About, save};
use crate::{StoreError, areas};

/// Replaces the requirements of the project or of one of its areas.
pub(crate) fn set_rules(
    tx: &Transaction<'_>,
    now: i64,
    _: &Principal,
    key: &str,
    area: Option<&str>,
    rules: &[Rule],
) -> Result<(), StoreError> {
    match area {
        Some(area) => {
            let area = areas::normalize(area).unwrap();
            replace(tx, now, key, &About::Area(&area), rules)
        }
        None => replace(tx, now, key, &About::Project, rules),
    }
}

/// Replaces the requirements of one task.
pub(crate) fn set_task_rules(
    tx: &Transaction<'_>,
    now: i64,
    _: &Principal,
    key: &str,
    number: i64,
    rules: &[Rule],
) -> Result<(), StoreError> {
    replace(tx, now, key, &About::Task(number), rules)
}

fn replace(
    tx: &Transaction<'_>,
    now: i64,
    key: &str,
    about: &About<'_>,
    rules: &[Rule],
) -> Result<(), StoreError> {
    let project = get_project(tx, key)?;
    let description = match about {
        About::Project => "What the whole project requires.".to_string(),
        About::Area(area) => format!("What the area {area} requires."),
        About::Task(number) => format!("What the task {key}-{number} requires."),
    };
    tx.execute(
        "DELETE FROM workflow WHERE project_id = ?1 AND description = ?2",
        params![project.id, description],
    )?;
    let mut ids = Vec::new();
    for rule in rules {
        let mut definitions = Vec::new();
        for name in &rule.definitions {
            let id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM test_definition WHERE project_id = ?1 AND name = ?2",
                    params![project.id, name],
                    |r| r.get(0),
                )
                .optional()?;
            definitions.push(id.unwrap());
        }
        ids.push(Rule {
            trigger: rule.trigger,
            mode: rule.mode,
            definitions,
            postpone_to: rule.postpone_to,
        });
    }
    let since = crate::events::latest_event_id(tx)?;
    save(tx, now, &project, since, about, &ids)?;
    crate::validation_triggers::register_consumer(tx, now)
}
