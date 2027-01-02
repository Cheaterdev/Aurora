use rusqlite::{Connection, params};

use crate::StoreError;

#[derive(Clone, Copy)]
pub(crate) struct Migration {
    pub(crate) version: i64,
    pub(crate) name: &'static str,
    pub(crate) sql: &'static str,
}

/// Append new migrations at the end with the next version number. Applied
/// migrations are never edited: the schema only moves forward.
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial",
        sql: include_str!("../migrations/0001_initial.sql"),
    },
    Migration {
        version: 2,
        name: "project_catalog",
        sql: include_str!("../migrations/0002_project_catalog.sql"),
    },
    Migration {
        version: 3,
        name: "issue_priority",
        sql: include_str!("../migrations/0003_issue_priority.sql"),
    },
    Migration {
        version: 4,
        name: "consumer_cursor",
        sql: include_str!("../migrations/0004_consumer_cursor.sql"),
    },
    Migration {
        version: 5,
        name: "auth",
        sql: include_str!("../migrations/0005_auth.sql"),
    },
    Migration {
        version: 6,
        name: "issue_links",
        sql: include_str!("../migrations/0006_issue_links.sql"),
    },
    Migration {
        version: 7,
        name: "comments",
        sql: include_str!("../migrations/0007_comments.sql"),
    },
    Migration {
        version: 8,
        name: "initiatives",
        sql: include_str!("../migrations/0008_initiatives.sql"),
    },
    Migration {
        version: 9,
        name: "documents",
        sql: include_str!("../migrations/0009_documents.sql"),
    },
    Migration {
        version: 10,
        name: "search",
        sql: include_str!("../migrations/0010_search.sql"),
    },
    Migration {
        version: 11,
        name: "agents",
        sql: include_str!("../migrations/0011_agents.sql"),
    },
    Migration {
        version: 12,
        name: "request_log",
        sql: include_str!("../migrations/0012_request_log.sql"),
    },
    Migration {
        version: 13,
        name: "prompt_templates",
        sql: include_str!("../migrations/0013_prompt_templates.sql"),
    },
    Migration {
        version: 14,
        name: "runs",
        sql: include_str!("../migrations/0014_runs.sql"),
    },
    Migration {
        version: 15,
        name: "worktrees",
        sql: include_str!("../migrations/0015_worktrees.sql"),
    },
    Migration {
        version: 16,
        name: "transcripts",
        sql: include_str!("../migrations/0016_transcripts.sql"),
    },
    Migration {
        version: 17,
        name: "run_queue",
        sql: include_str!("../migrations/0017_run_queue.sql"),
    },
    Migration {
        version: 18,
        name: "run_containment",
        sql: include_str!("../migrations/0018_run_containment.sql"),
    },
    Migration {
        version: 19,
        name: "run_usage",
        sql: include_str!("../migrations/0019_run_usage.sql"),
    },
    Migration {
        version: 20,
        name: "completion_policy",
        sql: include_str!("../migrations/0020_completion_policy.sql"),
    },
    Migration {
        version: 21,
        name: "confirmation",
        sql: include_str!("../migrations/0021_confirmation.sql"),
    },
    Migration {
        version: 22,
        name: "retention",
        sql: include_str!("../migrations/0022_retention.sql"),
    },
    Migration {
        version: 23,
        name: "agent_contexts",
        sql: include_str!("../migrations/0023_agent_contexts.sql"),
    },
    Migration {
        version: 24,
        name: "extensions",
        sql: include_str!("../migrations/0024_extensions.sql"),
    },
    Migration {
        version: 25,
        name: "context_resume",
        sql: include_str!("../migrations/0025_context_resume.sql"),
    },
    Migration {
        version: 26,
        name: "context_rules",
        sql: include_str!("../migrations/0026_context_rules.sql"),
    },
    Migration {
        version: 27,
        name: "context_delete",
        sql: include_str!("../migrations/0027_context_delete.sql"),
    },
    Migration {
        version: 28,
        name: "run_limit_hit",
        sql: include_str!("../migrations/0028_run_limit_hit.sql"),
    },
    Migration {
        version: 29,
        name: "automations",
        sql: include_str!("../migrations/0029_automations.sql"),
    },
    Migration {
        version: 30,
        name: "agent_manage_automations",
        sql: include_str!("../migrations/0030_agent_manage_automations.sql"),
    },
    Migration {
        version: 31,
        name: "webhooks",
        sql: include_str!("../migrations/0031_webhooks.sql"),
    },
    Migration {
        version: 32,
        name: "dashboards",
        sql: include_str!("../migrations/0032_dashboards.sql"),
    },
    Migration {
        version: 33,
        name: "issue_areas",
        sql: include_str!("../migrations/0033_issue_areas.sql"),
    },
    Migration {
        version: 34,
        name: "area_names",
        sql: include_str!("../migrations/0034_area_names.sql"),
    },
    Migration {
        version: 35,
        name: "coordinator_notes",
        sql: include_str!("../migrations/0035_coordinator_notes.sql"),
    },
    Migration {
        version: 36,
        name: "user_preference",
        sql: include_str!("../migrations/0036_user_preference.sql"),
    },
    Migration {
        version: 37,
        name: "import_source",
        sql: include_str!("../migrations/0037_import_source.sql"),
    },
    Migration {
        version: 38,
        name: "import_source_forget",
        sql: include_str!("../migrations/0038_import_source_forget.sql"),
    },
    Migration {
        version: 39,
        name: "workflows",
        sql: include_str!("../migrations/0039_workflows.sql"),
    },
    Migration {
        version: 40,
        name: "run_outcome",
        sql: include_str!("../migrations/0040_run_outcome.sql"),
    },
    Migration {
        version: 41,
        name: "workflow_engine",
        sql: include_str!("../migrations/0041_workflow_engine.sql"),
    },
    Migration {
        version: 42,
        name: "workflow_confirmation",
        sql: include_str!("../migrations/0042_workflow_confirmation.sql"),
    },
    Migration {
        version: 43,
        name: "workflow_limit_marker",
        sql: include_str!("../migrations/0043_workflow_limit_marker.sql"),
    },
    Migration {
        version: 44,
        name: "workflow_pause",
        sql: include_str!("../migrations/0044_workflow_pause.sql"),
    },
    Migration {
        version: 45,
        name: "workflow_hold_label",
        sql: include_str!("../migrations/0045_workflow_hold_label.sql"),
    },
    Migration {
        version: 46,
        name: "workflow_automatic_pause",
        sql: include_str!("../migrations/0046_workflow_automatic_pause.sql"),
    },
    Migration {
        version: 47,
        name: "workflow_plan_label",
        sql: include_str!("../migrations/0047_workflow_plan_label.sql"),
    },
    Migration {
        version: 48,
        name: "workflow_validated_plan",
        sql: include_str!("../migrations/0048_workflow_validated_plan.sql"),
    },
    Migration {
        version: 49,
        name: "workflow_plan_check",
        sql: include_str!("../migrations/0049_workflow_plan_check.sql"),
    },
    Migration {
        version: 50,
        name: "workflow_batch",
        sql: include_str!("../migrations/0050_workflow_batch.sql"),
    },
    Migration {
        version: 51,
        name: "workflow_template",
        sql: include_str!("../migrations/0051_workflow_template.sql"),
    },
    Migration {
        version: 52,
        name: "intake",
        sql: include_str!("../migrations/0052_intake.sql"),
    },
    Migration {
        version: 53,
        name: "intake_original",
        sql: include_str!("../migrations/0053_intake_original.sql"),
    },
    Migration {
        version: 54,
        name: "duplicate_links",
        sql: include_str!("../migrations/0054_duplicate_links.sql"),
    },
    Migration {
        version: 55,
        name: "triage_again",
        sql: include_str!("../migrations/0055_triage_again.sql"),
    },
    Migration {
        version: 56,
        name: "removal_requests",
        sql: include_str!("../migrations/0056_removal_requests.sql"),
    },
    Migration {
        version: 57,
        name: "removal_reminders",
        sql: include_str!("../migrations/0057_removal_reminders.sql"),
    },
    Migration {
        version: 58,
        name: "ideas",
        sql: include_str!("../migrations/0058_ideas.sql"),
    },
    Migration {
        version: 59,
        name: "idea_approval_search",
        sql: include_str!("../migrations/0059_idea_approval_search.sql"),
    },
    Migration {
        version: 60,
        name: "idea_requirement_order",
        sql: include_str!("../migrations/0060_idea_requirement_order.sql"),
    },
    Migration {
        version: 61,
        name: "idea_planning",
        sql: include_str!("../migrations/0061_idea_planning.sql"),
    },
    Migration {
        version: 62,
        name: "idea_breakdown",
        sql: include_str!("../migrations/0062_idea_breakdown.sql"),
    },
    Migration {
        version: 63,
        name: "idea_planner",
        sql: include_str!("../migrations/0063_idea_planner.sql"),
    },
    Migration {
        version: 64,
        name: "user_appearance",
        sql: include_str!("../migrations/0064_user_appearance.sql"),
    },
    Migration {
        version: 65,
        name: "workflow_layout",
        sql: include_str!("../migrations/0065_workflow_layout.sql"),
    },
    Migration {
        version: 66,
        name: "run_progress",
        sql: include_str!("../migrations/0066_run_progress.sql"),
    },
    Migration {
        version: 67,
        name: "project_contexts",
        sql: include_str!("../migrations/0067_project_contexts.sql"),
    },
    Migration {
        version: 68,
        name: "idea_planner_attention",
        sql: include_str!("../migrations/0068_idea_planner_attention.sql"),
    },
    Migration {
        version: 69,
        name: "idea_discovery",
        sql: include_str!("../migrations/0069_idea_discovery.sql"),
    },
    Migration {
        version: 70,
        name: "idea_evaluation",
        sql: include_str!("../migrations/0070_idea_evaluation.sql"),
    },
    Migration {
        version: 71,
        name: "inbox",
        sql: include_str!("../migrations/0071_inbox.sql"),
    },
    Migration {
        version: 72,
        name: "inbox_triage",
        sql: include_str!("../migrations/0072_inbox_triage.sql"),
    },
    Migration {
        version: 73,
        name: "workers",
        sql: include_str!("../migrations/0073_workers.sql"),
    },
    Migration {
        version: 74,
        name: "remote_runs",
        sql: include_str!("../migrations/0074_remote_runs.sql"),
    },
    Migration {
        version: 75,
        name: "remote_output",
        sql: include_str!("../migrations/0075_remote_output.sql"),
    },
    Migration {
        version: 76,
        name: "remote_copies",
        sql: include_str!("../migrations/0076_remote_copies.sql"),
    },
    Migration {
        version: 77,
        name: "settings",
        sql: include_str!("../migrations/0077_settings.sql"),
    },
    Migration {
        version: 78,
        name: "changes",
        sql: include_str!("../migrations/0078_changes.sql"),
    },
    Migration {
        version: 79,
        name: "integration",
        sql: include_str!("../migrations/0079_integration.sql"),
    },
    Migration {
        version: 80,
        name: "reviews",
        sql: include_str!("../migrations/0080_reviews.sql"),
    },
    Migration {
        version: 81,
        name: "review_comments",
        sql: include_str!("../migrations/0081_review_comments.sql"),
    },
    Migration {
        version: 82,
        name: "initiative_completion",
        sql: include_str!("../migrations/0082_initiative_completion.sql"),
    },
    Migration {
        version: 83,
        name: "review_agent_approvals",
        sql: include_str!("../migrations/0083_review_agent_approvals.sql"),
    },
    Migration {
        version: 84,
        name: "review_gate",
        sql: include_str!("../migrations/0084_review_gate.sql"),
    },
    Migration {
        version: 85,
        name: "run_restart",
        sql: include_str!("../migrations/0085_run_restart.sql"),
    },
    Migration {
        version: 86,
        name: "run_continue",
        sql: include_str!("../migrations/0086_run_continue.sql"),
    },
    Migration {
        version: 87,
        name: "firing_initiative",
        sql: include_str!("../migrations/0087_firing_initiative.sql"),
    },
    Migration {
        version: 88,
        name: "artifacts",
        sql: include_str!("../migrations/0088_artifacts.sql"),
    },
    Migration {
        version: 89,
        name: "artifact_review",
        sql: include_str!("../migrations/0089_artifact_review.sql"),
    },
    Migration {
        version: 90,
        name: "artifact_note",
        sql: include_str!("../migrations/0090_artifact_note.sql"),
    },
    Migration {
        version: 91,
        name: "artifact_retention",
        sql: include_str!("../migrations/0091_artifact_retention.sql"),
    },
    Migration {
        version: 92,
        name: "test_definitions",
        sql: include_str!("../migrations/0092_test_definitions.sql"),
    },
    Migration {
        version: 93,
        name: "validation_policy",
        sql: include_str!("../migrations/0093_validation_policy.sql"),
    },
    Migration {
        version: 94,
        name: "validation_runs",
        sql: include_str!("../migrations/0094_validation_runs.sql"),
    },
    Migration {
        version: 95,
        name: "validation_triggers",
        sql: include_str!("../migrations/0095_validation_triggers.sql"),
    },
    Migration {
        version: 96,
        name: "validation_gate",
        sql: include_str!("../migrations/0096_validation_gate.sql"),
    },
    Migration {
        version: 97,
        name: "context_paths",
        sql: include_str!("../migrations/0097_context_paths.sql"),
    },
    Migration {
        version: 98,
        name: "areas_into_contexts",
        sql: include_str!("../migrations/0098_areas_into_contexts.sql"),
    },
    Migration {
        version: 99,
        name: "nodeless_workflows_off",
        sql: include_str!("../migrations/0099_nodeless_workflows_off.sql"),
    },
    Migration {
        version: 100,
        name: "path_limits",
        sql: include_str!("../migrations/0100_path_limits.sql"),
    },
    Migration {
        version: 101,
        name: "blocks_without_engine",
        sql: include_str!("../migrations/0101_blocks_without_engine.sql"),
    },
    Migration {
        version: 102,
        name: "initiative_sketch",
        sql: include_str!("../migrations/0102_initiative_sketch.sql"),
    },
    Migration {
        version: 103,
        name: "workflow_rule",
        sql: include_str!("../migrations/0103_workflow_rule.sql"),
    },
    Migration {
        version: 104,
        name: IDEAS_INTO_INITIATIVES,
        sql: include_str!("../migrations/0104_ideas_into_initiatives.sql"),
    },
    Migration {
        version: 105,
        name: RULES_INTO_WORKFLOWS,
        sql: include_str!("../migrations/0105_rules_into_workflows.sql"),
    },
    Migration {
        version: 106,
        name: "uncommitted_runs",
        sql: include_str!("../migrations/0106_uncommitted_runs.sql"),
    },
    Migration {
        version: 107,
        name: "runs_ended_badly",
        sql: include_str!("../migrations/0107_runs_ended_badly.sql"),
    },
    Migration {
        version: 108,
        name: "worker_starts_at_revision",
        sql: include_str!("../migrations/0108_worker_starts_at_revision.sql"),
    },
    Migration {
        version: 109,
        name: "cycles",
        sql: include_str!("../migrations/0109_cycles.sql"),
    },
    Migration {
        version: 110,
        name: VALIDATION_RULES_INTO_WORKFLOWS,
        sql: include_str!("../migrations/0110_validation_rules_into_workflows.sql"),
    },
    Migration {
        version: 111,
        name: "require_open_cycle",
        sql: include_str!("../migrations/0111_require_open_cycle.sql"),
    },
    Migration {
        version: 112,
        name: "standing_message",
        sql: include_str!("../migrations/0112_standing_message.sql"),
    },
    Migration {
        version: 113,
        name: "teams",
        sql: include_str!("../migrations/0113_teams.sql"),
    },
    Migration {
        version: 114,
        name: THINGS_INTO_TEAMS,
        sql: include_str!("../migrations/0114_things_into_teams.sql"),
    },
    Migration {
        version: 115,
        name: "mention_notifications",
        sql: include_str!("../migrations/0115_mention_notifications.sql"),
    },
    Migration {
        version: 116,
        name: "team_removal",
        sql: include_str!("../migrations/0116_team_removal.sql"),
    },
    Migration {
        version: 117,
        name: "team_bases",
        sql: include_str!("../migrations/0117_team_bases.sql"),
    },
    Migration {
        version: 118,
        name: "team_base_builds",
        sql: include_str!("../migrations/0118_team_base_builds.sql"),
    },
    Migration {
        version: 119,
        name: "base_builds_on_workers",
        sql: include_str!("../migrations/0119_base_builds_on_workers.sql"),
    },
    Migration {
        version: 120,
        name: "area_instruction_versions",
        sql: include_str!("../migrations/0120_area_instruction_versions.sql"),
    },
    Migration {
        version: 121,
        name: "card_threads",
        sql: include_str!("../migrations/0121_card_threads.sql"),
    },
    Migration {
        version: 122,
        name: "thread_forks",
        sql: include_str!("../migrations/0122_thread_forks.sql"),
    },
    Migration {
        version: 123,
        name: "thread_seen_commit",
        sql: include_str!("../migrations/0123_thread_seen_commit.sql"),
    },
    Migration {
        version: 124,
        name: "questions",
        sql: include_str!("../migrations/0124_questions.sql"),
    },
    Migration {
        version: 125,
        name: "run_build_slot",
        sql: include_str!("../migrations/0125_run_build_slot.sql"),
    },
    Migration {
        version: 126,
        name: "coordinator",
        sql: include_str!("../migrations/0126_coordinator.sql"),
    },
    Migration {
        version: 127,
        name: "coordinator_follow",
        sql: include_str!("../migrations/0127_coordinator_follow.sql"),
    },
    Migration {
        version: 128,
        name: "thread_builds",
        sql: include_str!("../migrations/0128_thread_builds.sql"),
    },
    Migration {
        version: 129,
        name: "coordinator_model",
        sql: include_str!("../migrations/0129_coordinator_model.sql"),
    },
    Migration {
        version: 130,
        name: "worker_gone_folders",
        sql: include_str!("../migrations/0130_worker_gone_folders.sql"),
    },
    Migration {
        version: 131,
        name: "idea_state",
        sql: include_str!("../migrations/0131_idea_state.sql"),
    },
    Migration {
        version: 132,
        name: "card_chats",
        sql: include_str!("../migrations/0132_card_chats.sql"),
    },
    Migration {
        version: 133,
        name: "creates_tasks",
        sql: include_str!("../migrations/0133_creates_tasks.sql"),
    },
    Migration {
        version: 134,
        name: "whole_check",
        sql: include_str!("../migrations/0134_whole_check.sql"),
    },
    Migration {
        version: 135,
        name: "cycle_carry",
        sql: include_str!("../migrations/0135_cycle_carry.sql"),
    },
    Migration {
        version: 136,
        name: "initiative_cards",
        sql: include_str!("../migrations/0136_initiative_cards.sql"),
    },
    Migration {
        version: 137,
        name: "proposal_state",
        sql: include_str!("../migrations/0137_proposal_state.sql"),
    },
    Migration {
        version: 138,
        name: "answer_run",
        sql: include_str!("../migrations/0138_answer_run.sql"),
    },
    Migration {
        version: 139,
        name: INITIATIVES_INTO_CARDS,
        sql: include_str!("../migrations/0139_initiatives_into_cards.sql"),
    },
    Migration {
        version: 140,
        name: "card_review",
        sql: include_str!("../migrations/0140_card_review.sql"),
    },
    Migration {
        version: 141,
        name: "plan_approval",
        sql: include_str!("../migrations/0141_plan_approval.sql"),
    },
    Migration {
        version: 142,
        name: "approved_starts",
        sql: include_str!("../migrations/0142_approved_starts.sql"),
    },
    Migration {
        version: 143,
        name: "pause_apart",
        sql: include_str!("../migrations/0143_pause_apart.sql"),
    },
    Migration {
        version: 144,
        name: "board_choices",
        sql: include_str!("../migrations/0144_board_choices.sql"),
    },
    Migration {
        version: 145,
        name: "asked_question",
        sql: include_str!("../migrations/0145_asked_question.sql"),
    },
];

/// Needs code besides its SQL: see [`crate::idea_conversion`].
const IDEAS_INTO_INITIATIVES: &str = "ideas_into_initiatives";
/// Likewise: see `workflows/switch.rs`.
const RULES_INTO_WORKFLOWS: &str = "rules_into_workflows";
/// Likewise: see `workflows/validation_switch.rs`.
const VALIDATION_RULES_INTO_WORKFLOWS: &str = "validation_rules_into_workflows";

/// Likewise: see `team_upgrade.rs`.
const THINGS_INTO_TEAMS: &str = "things_into_teams";
/// Likewise: see `workflows/initiative_switch.rs`.
const INITIATIVES_INTO_CARDS: &str = "initiatives_into_cards";

/// The schema version this binary produces and understands.
pub fn latest_version() -> i64 {
    latest_of(MIGRATIONS)
}

pub(crate) fn latest_of(migrations: &[Migration]) -> i64 {
    migrations.last().map_or(0, |m| m.version)
}

/// The version recorded in the database (0 when it has none yet). Refuses a
/// database newer than `migrations`. Writes nothing.
pub(crate) fn recorded_version(
    conn: &Connection,
    migrations: &[Migration],
) -> Result<i64, StoreError> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
        [],
        |row| row.get(0),
    )?;
    let current: i64 = if has_table {
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )?
    } else {
        0
    };
    let latest = latest_of(migrations);
    if current > latest {
        return Err(StoreError::DatabaseTooNew {
            found: current,
            supported: latest,
        });
    }
    Ok(current)
}

/// Brings the database from `current` (see [`recorded_version`]) up to the
/// last of `migrations` and returns that version. Each migration runs in its
/// own transaction together with its bookkeeping row.
pub(crate) fn migrate(
    conn: &mut Connection,
    migrations: &[Migration],
    current: i64,
) -> Result<i64, StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version    INTEGER PRIMARY KEY,
            name       TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        )",
    )?;
    let latest = latest_of(migrations);

    for migration in migrations.iter().filter(|m| m.version > current) {
        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        if migration.name == IDEAS_INTO_INITIATIVES {
            crate::idea_conversion::run(&tx)?;
        }
        if migration.name == RULES_INTO_WORKFLOWS {
            crate::workflows::switch::run(&tx)?;
        }
        if migration.name == VALIDATION_RULES_INTO_WORKFLOWS {
            crate::workflows::validation_switch::run(&tx)?;
        }
        if migration.name == THINGS_INTO_TEAMS {
            crate::team_upgrade::run(&tx)?;
        }
        if migration.name == INITIATIVES_INTO_CARDS {
            crate::workflows::initiative_switch::run(&tx)?;
        }
        crate::failpoints::hit(crate::failpoints::Point::MidMigration);
        tx.execute(
            "INSERT INTO schema_version (version, name, applied_at)
             VALUES (?1, ?2, CAST(unixepoch('subsec') * 1000 AS INTEGER))",
            params![migration.version, migration.name],
        )?;
        tx.commit()?;
        tracing::info!(
            version = migration.version,
            name = migration.name,
            "applied migration"
        );
    }
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_contiguous_from_one() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(m.version, i as i64 + 1);
        }
    }
}
