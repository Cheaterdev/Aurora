//! The review built into every card. When a run reports its card finished, a
//! different agent is asked to review the change ([`start`]). Its approval
//! leads to the project's check, the merge and Done, which the server carries
//! out ([`next`], [`complete`]); a request for changes sends the card back to
//! its builder at most [`MAX_ROUNDS`] times. Everything Aurora cannot settle
//! this way waits for a person in the Inbox ([`to_person`]).
//!
//! | state | the card |
//! |---|---|
//! | `reviewing` | waits for the reviewer's decision |
//! | `returned` | was sent back and waits for its builder |
//! | `passed` | was approved; it is merged and completed once nobody has to confirm it |
//! | `person` | is a person's to decide |
//! | `done` | was completed |
//!
//! Aurora merges and moves in the owner's name, as the project's settings
//! allow: with "allow integration" off nothing is merged.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::completion::{self, CheckSpec, Work};
use crate::issues::{self, MoveTarget};
use crate::projects::{Rejection, get_project};
use crate::reviews::{self, Verdict};

/// How often a card is sent back to its builder before a person is asked.
pub const MAX_ROUNDS: i64 = 2;
const MAX_QUOTED_CHARS: usize = 4000;

/// Who Aurora acts as when it merges and completes a card.
fn owner(conn: &Connection) -> Result<Option<Principal>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM user WHERE role = 'owner' AND disabled = 0 ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .map(|user_id| Principal {
            user_id,
            role: Role::Owner,
            scope: Scope::Write,
        }))
}

/// What the rules know about one card's review.
struct State {
    review_id: i64,
    reviewer: i64,
    builder_run: i64,
    state: String,
    rounds: i64,
}

fn state_of(conn: &Connection, issue_id: i64) -> Result<Option<State>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT review_id, reviewer_user_id, builder_run_id, state, rounds
             FROM card_review WHERE issue_id = ?1",
            [issue_id],
            |row| {
                Ok(State {
                    review_id: row.get(0)?,
                    reviewer: row.get(1)?,
                    builder_run: row.get(2)?,
                    state: row.get(3)?,
                    rounds: row.get(4)?,
                })
            },
        )
        .optional()?)
}

fn set_state(
    conn: &Connection,
    now: i64,
    issue_id: i64,
    state: &str,
    rounds: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE card_review SET state = ?1, rounds = ?2, updated = ?3 WHERE issue_id = ?4",
        params![state, rounds, now, issue_id],
    )?;
    Ok(())
}

/// Puts the card before a person, with `why` in the Inbox.
pub fn to_person(
    tx: &Transaction<'_>,
    now: i64,
    issue_id: i64,
    why: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE card_review SET state = 'person', updated = ?1 WHERE issue_id = ?2",
        params![now, issue_id],
    )?;
    crate::confirmation::hand_over(tx, now, None, issue_id, why, None)
}

/// A larger number for a dearer model; `None` when the name does not say.
fn price_class(model: Option<&str>) -> Option<u8> {
    let model = model?.to_ascii_lowercase();
    ["haiku", "sonnet", "opus", "fable"]
        .iter()
        .zip(1..)
        .find_map(|(name, class)| model.contains(name).then_some(class))
}

/// The agent to review a change: never one that made a revision of it (or a
/// copy of one that did). The card's earlier reviewer goes on; else one whose
/// name or description says it reviews, then one on a cheaper model than the
/// builder's, then a team that works on anyone's cards.
pub(crate) fn reviewer_for(
    conn: &Connection,
    project_id: i64,
    change_id: i64,
    builder: i64,
    earlier: Option<i64>,
) -> Result<Option<i64>, StoreError> {
    let built_with: Option<String> =
        conn.query_row("SELECT model FROM agent WHERE id = ?1", [builder], |row| {
            row.get(0)
        })?;
    let built_with = price_class(built_with.as_deref());
    let mut stmt = conn.prepare(
        "SELECT a.user_id, a.model, a.duty = 'role', u.name || ' ' || a.description, a.id
         FROM agent a
         JOIN user u ON u.id = a.user_id
         JOIN agent_project ap ON ap.agent_id = a.id AND ap.project_id = ?1
         WHERE a.enabled = 1 AND u.role = 'agent' AND u.disabled = 0
           AND a.role = 'worker' AND a.builtin_planner = 0
           AND COALESCE(a.shares_limits_of, a.id) NOT IN (
               SELECT COALESCE(m.shares_limits_of, m.id)
               FROM change_revision v JOIN run r ON r.id = v.run_id
               JOIN agent m ON m.id = r.agent_id
               WHERE v.change_id = ?2
               UNION SELECT COALESCE(shares_limits_of, id) FROM agent WHERE id = ?3)",
    )?;
    let mut found = stmt
        .query_map(params![project_id, change_id, builder], |row| {
            let user: i64 = row.get(0)?;
            let model: Option<String> = row.get(1)?;
            let role_team: bool = row.get(2)?;
            let words: String = row.get(3)?;
            let price = match (price_class(model.as_deref()), built_with) {
                (Some(own), Some(built)) if own < built => 0,
                (Some(own), Some(built)) if own > built => 2,
                _ => 1,
            };
            let key = (
                Some(user) != earlier,
                !words.to_ascii_lowercase().contains("review"),
                price,
                !role_team,
                row.get::<_, i64>(4)?,
            );
            Ok((key, user))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    found.sort();
    Ok(found.first().map(|(_, user)| *user))
}

/// The run `run_id` reports its card finished: the change is put up for
/// review, or, when no agent can review it, the card waits for a person. A
/// card whose work has not begun (and that got no commit) is left alone.
pub(crate) fn start(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    run_id: i64,
    committed: bool,
) -> Result<(), StoreError> {
    let Some(card) = crate::confirmation::built_card(tx, run_id, committed)? else {
        return Ok(());
    };
    let (agent_id, uncommitted): (i64, i64) = tx.query_row(
        "SELECT agent_id, COALESCE(json_extract(repo_evidence, '$.uncommitted_count'), 0)
         FROM run WHERE id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let earlier = state_of(tx, card.issue_id)?;
    let person = |why: &str| {
        let note = format!(
            "{} reports the task finished. Nothing has reviewed it: {why}. Look at the work and \
             the handoff comment.",
            card.agent
        );
        tx.execute(
            "DELETE FROM card_review WHERE issue_id = ?1",
            [card.issue_id],
        )?;
        crate::confirmation::hand_over(tx, now, actor, card.issue_id, &note, Some(run_id))
    };
    let newest: Option<(i64, i64)> = tx
        .query_row(
            "SELECT c.id, v.id FROM change c JOIN change_revision v ON v.change_id = c.id
             WHERE c.issue_id = ?1 AND c.state IN ('open', 'published')
             ORDER BY v.id DESC LIMIT 1",
            [card.issue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((change_id, revision_id)) = newest else {
        return person("there is no committed change a reviewer could read");
    };
    if uncommitted > 0 {
        return person("files were left uncommitted, which a reviewer cannot read");
    }
    let decided: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM review r JOIN review_decision d ON d.review_id = r.id
                        WHERE r.revision_id = ?1)",
        [revision_id],
        |row| row.get(0),
    )?;
    if decided {
        return person("nothing new was committed since the last review decision");
    }
    let project_id: i64 = tx.query_row(
        "SELECT project_id FROM issue WHERE id = ?1",
        [card.issue_id],
        |row| row.get(0),
    )?;
    let Some(reviewer) = reviewer_for(
        tx,
        project_id,
        change_id,
        agent_id,
        earlier.as_ref().map(|s| s.reviewer),
    )?
    else {
        return person(
            "no other agent team can work in this project; add a second team to have cards \
             reviewed",
        );
    };
    let review_id = reviews::ensure_asked(tx, now, change_id, revision_id, reviewer)?;
    let rounds = earlier
        .filter(|s| s.state == "returned")
        .map_or(0, |s| s.rounds);
    tx.execute(
        "INSERT INTO card_review
             (issue_id, review_id, reviewer_user_id, builder_run_id, state, rounds, updated)
         VALUES (?1, ?2, ?3, ?4, 'reviewing', ?5, ?6)
         ON CONFLICT (issue_id) DO UPDATE SET
             review_id = excluded.review_id, reviewer_user_id = excluded.reviewer_user_id,
             builder_run_id = excluded.builder_run_id, state = excluded.state,
             rounds = excluded.rounds, updated = excluded.updated",
        params![card.issue_id, review_id, reviewer, run_id, rounds, now],
    )?;
    crate::confirmation::hold_for_review(tx, now, card.issue_id)
}

/// Whether the reviewer Aurora chose for the review approved it.
pub(crate) fn approved(conn: &Connection, review_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM card_review c JOIN review_decision d
                 ON d.review_id = c.review_id AND d.actor_id = c.reviewer_user_id
             WHERE c.review_id = ?1 AND d.decision = 'approve'
               AND d.id = (SELECT MAX(id) FROM review_decision
                           WHERE review_id = d.review_id AND actor_id = d.actor_id))",
        [review_id],
        |row| row.get(0),
    )?)
}

/// A decision was recorded on the review. The chosen reviewer's counts, and a
/// person's.
pub(crate) fn decided(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    issue_id: i64,
    review_id: i64,
    verdict: Verdict,
    note: Option<&str>,
) -> Result<(), StoreError> {
    let Some(state) = state_of(tx, issue_id)? else {
        return Ok(());
    };
    let person = actor.role != Role::Agent;
    let open = state.state == "reviewing" || (person && state.state == "person");
    if state.review_id != review_id || !open || !(person || actor.user_id == state.reviewer) {
        return Ok(());
    }
    match verdict {
        Verdict::Approve => {
            // A person who was asked answers by approving.
            if state.state == "person" {
                crate::confirmation::confirmed_by_move(tx, now, issue_id)?;
            }
            set_state(tx, now, issue_id, "passed", state.rounds)?;
            crate::confirmation::review_passed(tx, now, issue_id)
        }
        Verdict::RequestChanges => send_back(
            tx,
            now,
            issue_id,
            note.unwrap_or("the reviewer asked for changes"),
        ),
        Verdict::Reject => to_person(
            tx,
            now,
            issue_id,
            "the review rejected the change. Look at the review on the card.",
        ),
    }
}

/// The card goes back to its builder, whose next run reads the findings in its
/// first message; after [`MAX_ROUNDS`] a person is asked instead.
pub fn send_back(
    tx: &Transaction<'_>,
    now: i64,
    issue_id: i64,
    findings: &str,
) -> Result<(), StoreError> {
    let Some(state) = state_of(tx, issue_id)? else {
        return Ok(());
    };
    let findings: String = findings.chars().take(500).collect();
    if state.rounds >= MAX_ROUNDS {
        let why = format!(
            "the work was sent back {MAX_ROUNDS} times and still does not pass. The newest \
             finding: {findings}"
        );
        return to_person(tx, now, issue_id, &why);
    }
    // What a person was asked is answered by sending the work back.
    if state.state == "person" {
        crate::confirmation::reopened(tx, now, issue_id)?;
    }
    set_state(tx, now, issue_id, "returned", state.rounds + 1)?;
    if crate::run_restart::rework(tx, now, state.builder_run)? {
        return Ok(());
    }
    let why = format!("the builder could not be started again. The finding: {findings}");
    to_person(tx, now, issue_id, &why)
}

/// The reviewer's run for `review_id` ended for good. Without a decision the
/// result is one the reviewer could not check.
pub(crate) fn review_run_ended(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    review_id: i64,
    why: Option<&str>,
) -> Result<(), StoreError> {
    let issue: Option<i64> = tx
        .query_row(
            "SELECT c.issue_id FROM card_review c
             JOIN run r ON r.id = ?1 AND r.issue_id = c.issue_id
             JOIN agent a ON a.id = r.agent_id AND a.user_id = c.reviewer_user_id
             WHERE c.review_id = ?2 AND c.state = 'reviewing'",
            [run_id, review_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(issue_id) = issue else {
        return Ok(());
    };
    unreviewed(tx, now, issue_id, why.unwrap_or("its run gave no decision"))
}

/// No run could be started for the reviewer of `review_id`.
pub fn not_started(
    tx: &Transaction<'_>,
    now: i64,
    review_id: i64,
    why: &str,
) -> Result<(), StoreError> {
    let issue: Option<i64> = tx
        .query_row(
            "SELECT issue_id FROM card_review WHERE review_id = ?1 AND state = 'reviewing'",
            [review_id],
            |row| row.get(0),
        )
        .optional()?;
    match issue {
        Some(issue_id) => unreviewed(tx, now, issue_id, why),
        None => Ok(()),
    }
}

fn unreviewed(tx: &Transaction<'_>, now: i64, issue_id: i64, why: &str) -> Result<(), StoreError> {
    let why: String = why.chars().take(500).collect();
    let note = format!("the reviewer could not check the work: {why}");
    to_person(tx, now, issue_id, &note)
}

/// Records the run `run_id` as a reviewer's run for `review_id`.
pub fn mark_run(tx: &Transaction<'_>, run_id: i64, review_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET review_of = ?1 WHERE id = ?2",
        [review_id, run_id],
    )?;
    Ok(())
}

/// A card that passed its review and that nobody has to confirm first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passed {
    pub issue_id: i64,
    pub project: String,
    pub number: i64,
    pub review_id: i64,
}

/// The cards to merge and complete now.
pub fn waiting(conn: &Connection) -> Result<Vec<Passed>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.id, p.key, i.number, c.review_id
         FROM card_review c INDEXED BY card_review_passed
         JOIN issue i ON i.id = c.issue_id
         JOIN project p ON p.id = i.project_id
         JOIN \"column\" col ON col.id = i.column_id
         LEFT JOIN issue_confirmation ic ON ic.issue_id = i.id
         WHERE c.state = 'passed' AND i.archived = 0 AND col.state_type <> 'canceled'
           AND COALESCE(ic.state, 'confirmed') = 'confirmed'
         ORDER BY c.updated, i.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Passed {
            issue_id: row.get(0)?,
            project: row.get(1)?,
            number: row.get(2)?,
            review_id: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What a passed card needs next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The project's completion check, then the merge.
    Merge {
        actor: Principal,
        check: Option<CheckSpec>,
    },
    /// The change is in the base branch already.
    Complete,
    /// Only a person can go on, for this reason.
    Person(String),
}

pub fn next(conn: &Connection, card: &Passed) -> Result<Next, StoreError> {
    let project = get_project(conn, &card.project)?;
    let change = crate::changes::for_issue(conn, &card.project, card.number)?;
    let Some(change) = change else {
        return Ok(Next::Person("the card has no change to merge".into()));
    };
    if change.state == crate::changes::ChangeState::Integrated {
        return Ok(Next::Complete);
    }
    let policy = completion::policy_of(conn, project.id)?;
    if let Some(why) = completion::unmet(conn, &project, card.issue_id, &policy)? {
        return Ok(Next::Person(format!("the review passed, but {why}")));
    }
    if !crate::integration::allowed(conn, project.id)? {
        return Ok(Next::Person(
            "the review passed, but Aurora did not merge the change: integration is off for this \
             project. Turn on \"allow integration\" in the project's settings, then integrate the \
             change on the card."
                .into(),
        ));
    }
    let Some(actor) = owner(conn)? else {
        return Ok(Next::Person(
            "the review passed, but there is no owner".into(),
        ));
    };
    let check = match (policy.require_check, policy.check_command) {
        (true, Some(command)) => Some(CheckSpec {
            command,
            dir: policy.check_dir,
            timeout_seconds: policy.check_timeout_seconds,
            work: match (&project.repo_path, change.revisions.last()) {
                (Some(repo), Some(newest)) => Some(Work::Here {
                    issue_id: card.issue_id,
                    repo: repo.clone(),
                    run: None,
                    recorded: Some(newest.revision.clone()),
                }),
                _ => None,
            },
        }),
        _ => None,
    };
    Ok(Next::Merge { actor, check })
}

/// Text from outside, safe to quote in a comment: it mentions nobody.
fn quoted(text: &str) -> String {
    let start = text.chars().count().saturating_sub(MAX_QUOTED_CHARS);
    let text: String = text.chars().skip(start).collect();
    text.replace('@', "@\u{200b}").replace("```", "'''")
}

fn comment(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    card: &Passed,
    body: String,
) -> Result<(), StoreError> {
    let body = NewComment { body, parent: None };
    comments::add_comment(tx, now, actor, &card.project, card.number, body)?;
    Ok(())
}

/// The approved change did not pass the check or does not merge: a comment says
/// so and the card goes back to its builder.
pub fn failed_after_review(
    tx: &Transaction<'_>,
    now: i64,
    card: &Passed,
    what: &str,
    detail: &str,
) -> Result<(), StoreError> {
    if state_of(tx, card.issue_id)?.is_none_or(|s| s.state != "passed") {
        return Ok(());
    }
    if let Some(actor) = owner(tx)? {
        let body = format!(
            "[Aurora] The review passed, but {what}:\n\n```\n{}\n```",
            quoted(detail)
        );
        comment(tx, now, &actor, card, body)?;
    }
    send_back(tx, now, card.issue_id, what)
}

/// Moves the merged card into the first completed column.
pub fn complete(tx: &Transaction<'_>, now: i64, card: &Passed) -> Result<(), StoreError> {
    let Some(state) = state_of(tx, card.issue_id)? else {
        return Ok(());
    };
    if state.state != "passed" {
        return Ok(());
    }
    let Some(actor) = owner(tx)? else {
        return to_person(tx, now, card.issue_id, "there is no owner");
    };
    let done: bool = tx.query_row(
        "SELECT c.state_type = 'completed' FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.id = ?1",
        [card.issue_id],
        |row| row.get(0),
    )?;
    if !done {
        let project = get_project(tx, &card.project)?;
        let column: Option<i64> = tx
            .query_row(
                "SELECT id FROM \"column\" WHERE project_id = ?1 AND state_type = 'completed'
                 ORDER BY position, id LIMIT 1",
                [project.id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(column_id) = column else {
            let why = "the project has no completed column";
            return to_person(tx, now, card.issue_id, why);
        };
        let target = MoveTarget {
            column_id,
            ..MoveTarget::default()
        };
        let moved = issues::move_issue_with(
            tx,
            now,
            &actor,
            &card.project,
            card.number,
            target,
            Some(completion::Passed::by_review()),
        );
        match moved {
            Ok(_) => {}
            // A workflow refuses the move; that is for a person to sort out.
            Err(StoreError::Rejected(Rejection::Conflict(why))) => {
                let why = format!("the change is merged, but the card cannot be completed: {why}");
                return to_person(tx, now, card.issue_id, &why);
            }
            Err(err) => return Err(err),
        }
    }
    set_state(tx, now, card.issue_id, "done", state.rounds)?;
    let body = "[Aurora] The review passed, the change is merged and the card is done.";
    comment(tx, now, &actor, card, body.to_string())
}
