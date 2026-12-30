//! The upgrade step that leaves initiatives behind: each becomes a top card
//! (see [`crate::initiative_cards`]) and workflows that waited for a finished
//! initiative are switched off.
//!
//! They are not rewritten. A finished initiative has no card, so such a
//! workflow begins by making one, which nothing about a finished top card can
//! do. Their definitions stay as they are for a person to redo.

use super::*;
use crate::initiatives::COMPLETED_KIND;

const WHY: &str = "initiatives are now top cards, so none will be completed again. To act when \
                   a whole result is done, use a card moving to a completed column with the \
                   condition \"Top card with subtasks\"";

/// Safe to repeat.
pub fn run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::initiative_cards::convert(tx)?;
    let waiting: Vec<(i64, String, String)> = tx
        .prepare(
            "SELECT w.id, p.key, MIN(l.link_key) FROM workflow w
             JOIN workflow_link l ON l.workflow_id = w.id
             JOIN project p ON p.id = w.project_id
             WHERE w.enabled = 1 AND l.trigger_kind = ?1
             GROUP BY w.id ORDER BY w.id",
        )?
        .query_map([COMPLETED_KIND], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let now = crate::now_millis();
    for (id, key, link) in waiting {
        let problem = Problem {
            path: format!("links.{link}"),
            message: WHY.into(),
        };
        switch::switch_off(tx, now, &get_project(tx, &key)?, id, &[problem])?;
    }
    Ok(())
}
