//! What would stop the work of a plan once it is approved, so that the person
//! can fix it where they approve. It only reads; the rules that do stop the
//! work are the coordinator's, the review's and the gates'.
//!
//! Whether a team's AI tool can run depends on the computer, so the server
//! looks at that itself, for [`Blockers::agents`].

use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;
use crate::projects::{StateType, get_project};
use crate::{card_review, coordinator, cycles, idea_state, integration, parents, plan_approval};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Blockers {
    /// The coordinator is paused, which holds approved plans too.
    pub paused: bool,
    /// Resuming also starts the ready cards of the open cycle.
    pub resumes_cycle: bool,
    /// "Allow integration" is off: a reviewed card stops at the merge.
    pub integration_off: bool,
    /// No second agent team could review the work.
    pub unreviewed: bool,
    /// Tasks that have no team and no area that gives one.
    pub without_team: Vec<i64>,
    /// Teams of the plan that are off or may not work on the project.
    pub teams_off: Vec<String>,
    /// Today's starts are used up; the limit that would let work go on, when
    /// there is a higher one.
    pub day_used_up: Option<Option<i64>>,
    /// Agents work only on the open cycle, and the plan is not in it.
    pub outside_cycle: bool,
    /// The agents that would build or review, for the server to check that
    /// each has an AI tool it can run.
    pub agents: Vec<i64>,
}

/// Why giving the card a team starts nothing, while it or a card above it is
/// an idea or a proposal.
pub fn held(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    idea_state::refusal(conn, issue_id)
}

/// What stands in the way of the plan under the card. Nothing when no plan
/// waits for approval.
pub fn of_plan(
    conn: &Connection,
    project: &str,
    number: i64,
    now: i64,
) -> Result<Blockers, StoreError> {
    let mut found = Blockers::default();
    let Some(plan) = plan_approval::pending_of(conn, project, number)? else {
        return Ok(found);
    };
    let project = get_project(conn, project)?;
    let settings = coordinator::settings(conn, project.id)?;
    found.paused = settings.state == coordinator::State::Paused;
    found.resumes_cycle = settings.switched_on();

    let card = |number: i64| {
        conn.query_row(
            "SELECT i.id, i.assignee_id, i.context_id, c.state_type
             FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.project_id = ?1 AND i.number = ?2",
            [project.id, number],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, StateType>(3)?,
                ))
            },
        )
    };
    let mut builders = Vec::new();
    let mut in_cycle = cycles::in_open_cycle(conn, card(number)?.0)?;
    let mut all_in_cycle = true;
    let mut held_by_someone = false;
    for task in &plan.tasks {
        let (id, assignee, area, state) = card(task.number)?;
        if matches!(state, StateType::Started | StateType::Completed)
            || parents::has_subtasks(conn, id)?
        {
            continue;
        }
        let holder = match (assignee, area) {
            (Some(holder), _) => Some(holder),
            (None, Some(area)) => coordinator::area_team(conn, area)?,
            (None, None) => None,
        };
        let Some(holder) = holder else {
            found.without_team.push(task.number);
            continue;
        };
        held_by_someone = true;
        let agent: Option<(i64, String, bool)> = conn
            .query_row(
                "SELECT a.id, u.name, a.enabled = 1 AND u.disabled = 0
                        AND EXISTS (SELECT 1 FROM agent_project ap
                                    WHERE ap.agent_id = a.id AND ap.project_id = ?2)
                 FROM agent a JOIN user u ON u.id = a.user_id WHERE a.user_id = ?1",
                [holder, project.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        match agent {
            // People's task: Aurora starts nothing for it.
            None => {}
            Some((_, name, false)) => {
                if !found.teams_off.contains(&name) {
                    found.teams_off.push(name);
                }
            }
            Some((agent, _, true)) => {
                all_in_cycle &= cycles::in_open_cycle(conn, id)?;
                if !builders.contains(&agent) {
                    builders.push(agent);
                }
            }
        }
    }
    in_cycle |= all_in_cycle;

    for &builder in &builders {
        // No change yet, so no revision rules anyone out but the builder.
        let reviewer = card_review::reviewer_for(conn, project.id, 0, builder, None)?;
        let reviewer: Option<i64> = match reviewer {
            Some(user) => conn
                .query_row("SELECT id FROM agent WHERE user_id = ?1", [user], |row| {
                    row.get(0)
                })
                .optional()?,
            None => None,
        };
        found.unreviewed |= reviewer.is_none();
        for agent in [Some(builder), reviewer].into_iter().flatten() {
            if !found.agents.contains(&agent) {
                found.agents.push(agent);
            }
        }
    }
    // With no team on any task, say already that two teams are needed.
    if !held_by_someone && !plan.tasks.is_empty() {
        let teams: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT COALESCE(a.shares_limits_of, a.id)) FROM agent a
             JOIN user u ON u.id = a.user_id
             JOIN agent_project ap ON ap.agent_id = a.id AND ap.project_id = ?1
             WHERE a.enabled = 1 AND u.disabled = 0 AND a.role = 'worker'
               AND a.builtin_planner = 0",
            [project.id],
            |row| row.get(0),
        )?;
        found.unreviewed = teams < 2;
    }

    if !builders.is_empty() {
        found.integration_off = !integration::allowed(conn, project.id)?;
        found.outside_cycle = !in_cycle && cycles::required(conn, project.id)?;
        let started = coordinator::started_today(conn, project.id, now)?;
        if started >= settings.daily_limit {
            let higher =
                (started + coordinator::DEFAULT_DAILY_LIMIT).min(coordinator::MAX_DAILY_LIMIT);
            found.day_used_up = Some((higher > started).then_some(higher));
        }
    }
    Ok(found)
}
