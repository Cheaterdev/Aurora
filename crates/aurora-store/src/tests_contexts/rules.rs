//! Choosing the context of a run: rules by label and issue type, the default,
//! a person's pick, single-context agents, a missing or archived context, who
//! may write rules, the reason on the run and the stored first message.

use super::*;
use crate::contexts::{Pick, Rule, RuleKind, Rules, get_rules, set_rules};
use crate::runs::{
    Created, Limits, RunStatus, create_run_choosing, get_run, queue_view, set_message,
};

fn new_run(agent: i64, number: i64) -> NewRun {
    NewRun {
        agent_id: agent,
        project: "TRK".into(),
        number,
        reason: RunReason::Assigned,
        trigger_event_id: None,
        message: None,
        template_source: None,
        template_id: None,
        edited: false,
        boot_id: "b".into(),
        failed: None,
        worktree_root: None,
        base_branch: None,
        comment_id: None,
        limits: Some(Limits::default()),
    }
}

fn label_rule(value: &str, context: &str) -> Rule {
    Rule {
        kind: RuleKind::Label,
        value: value.into(),
        context: context.into(),
    }
}

#[tokio::test]
async fn project_context_controls_runs_and_snapshots_the_instructions() {
    use crate::project_contexts::{self, ContextInput, LinkInput};

    let w = with_issues().await;
    let builder = w.builder.0;
    let other = w.coordinator.0;
    w.store
        .write(move |tx| {
            let actor = owner();
            create_context(tx, 10, &actor, other, named("legacy"))?;
            set_rules(
                tx,
                11,
                &actor,
                other,
                Rules {
                    default_context: Some("legacy".into()),
                    rules: Vec::new(),
                },
            )?;
            let context = project_contexts::save(
                tx,
                11,
                &actor,
                "TRK",
                None,
                ContextInput {
                    name: "UI".into(),
                    instructions: Some("Original instructions".into()),
                    archived: false,
                    paths: None,
                    limit_paths: None,
                    owns: None,
                },
            )?;
            project_contexts::set_link(
                tx,
                12,
                &actor,
                "TRK",
                context.id,
                builder,
                LinkInput::default(),
            )?;
            for number in 1..=4 {
                crate::issues::update_issue(
                    tx,
                    13,
                    &actor,
                    "TRK",
                    number,
                    crate::issues::IssuePatch {
                        context_id: Some(Some(context.id)),
                        ..Default::default()
                    },
                )?;
            }
            let first = create_run_choosing(tx, 14, Some(1), new_run(builder, 1), &Pick::Auto)?.run;
            assert_eq!(first.project_context_id, Some(context.id));
            assert_eq!(first.context_name.as_deref(), Some("UI"));
            let same_link =
                create_run_choosing(tx, 15, Some(1), new_run(builder, 3), &Pick::Auto)?.run;
            assert_eq!(same_link.status, RunStatus::Queued);
            assert_eq!(same_link.context_id, first.context_id);
            let unlinked =
                create_run_choosing(tx, 16, Some(1), new_run(other, 2), &Pick::Auto)?.run;
            assert!(unlinked.context_id.is_none());
            assert_eq!(
                unlinked.context_reason.as_deref(),
                Some("agent is not linked to the task context")
            );
            let blank = create_run_choosing(tx, 17, Some(1), new_run(other, 5), &Pick::Auto)?.run;
            assert!(blank.context_id.is_none());
            assert_eq!(
                blank.context_reason.as_deref(),
                Some("no task context selected")
            );
            project_contexts::save(
                tx,
                18,
                &actor,
                "TRK",
                Some(context.id),
                ContextInput {
                    name: "Renamed".into(),
                    instructions: Some("New instructions".into()),
                    archived: false,
                    paths: None,
                    limit_paths: None,
                    owns: None,
                },
            )?;
            let next = create_run_choosing(tx, 19, Some(1), new_run(builder, 4), &Pick::Auto)?.run;
            assert_ne!(next.context_id, first.context_id);
            assert_eq!(next.project_context_revision, Some(2));
            let private = first.context_id.unwrap();
            assert!(contexts::get_context(tx, &actor, private).is_err());
            assert_eq!(
                contexts::context_config(tx, private)?.instructions,
                "Original instructions"
            );
            assert_eq!(
                get_run(tx, first.id)?.run.context_name.as_deref(),
                Some("UI")
            );
            Ok(())
        })
        .await
        .unwrap();
}

fn type_rule(value: &str, context: &str) -> Rule {
    Rule {
        kind: RuleKind::IssueType,
        value: value.into(),
        context: context.into(),
    }
}

/// The world plus issues TRK-2..TRK-6:
/// 2 `ui`, 3 type Bug, 4 Bug and `ui`, 5 plain, 6 `core`, 7 plain.
async fn with_issues() -> World {
    let w = world().await;
    w.store
        .write(|tx| {
            let bug = projects::create_issue_type(tx, 3, "TRK", "Bug")?.id;
            let ui = projects::create_label(tx, 3, "TRK", "ui", "#aaaaaa")?.id;
            let core = projects::create_label(tx, 3, "TRK", "core", "#bbbbbb")?.id;
            let task =
                tx.query_row("SELECT id FROM issue_type WHERE name = 'Task'", [], |row| {
                    row.get::<_, i64>(0)
                })?;
            for (type_id, labels) in [
                (task, vec![ui]),
                (bug, vec![]),
                (bug, vec![ui]),
                (task, vec![]),
                (task, vec![core]),
                (task, vec![]),
            ] {
                issues::create_issue(
                    tx,
                    4,
                    "TRK",
                    NewIssue {
                        title: "another".into(),
                        type_id: Some(type_id),
                        labels,
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    w
}

async fn set(w: &World, agent: i64, rules: Vec<Rule>, default: Option<&str>) {
    let default_context = default.map(str::to_string);
    w.store
        .write(move |tx| {
            set_rules(
                tx,
                5,
                &owner(),
                agent,
                Rules {
                    rules,
                    default_context,
                },
            )
        })
        .await
        .unwrap();
}

async fn start(w: &World, agent: i64, number: i64, pick: Pick) -> Created {
    w.store
        .write(move |tx| create_run_choosing(tx, 100, None, new_run(agent, number), &pick))
        .await
        .unwrap()
}

async fn context_name(w: &World, id: Option<i64>) -> Option<String> {
    let id = id?;
    Some(context_of(w, id).await.name)
}

async fn context_of(w: &World, id: i64) -> contexts::Context {
    w.store
        .read(move |c| contexts::context_config(c, id))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_first_rule_that_matches_decides_and_the_default_catches_the_rest() {
    let w = with_issues().await;
    let agent = w.builder.0;
    set(
        &w,
        agent,
        vec![
            label_rule("UI", "Interface"),
            type_rule("bug", "Fixes"),
            label_rule("core", "Core"),
        ],
        Some("Triage"),
    )
    .await;

    // Names are compared without regard to case.
    let ui = start(&w, agent, 2, Pick::Auto).await.run;
    assert_eq!(
        context_name(&w, ui.context_id).await.as_deref(),
        Some("Interface")
    );
    assert_eq!(
        ui.context_reason.as_deref(),
        Some(r#"rule 1 (label "UI"); context created by the rule"#)
    );
    let bug = start(&w, agent, 3, Pick::Auto).await.run;
    assert_eq!(
        context_name(&w, bug.context_id).await.as_deref(),
        Some("Fixes")
    );
    assert!(
        bug.context_reason
            .as_deref()
            .unwrap()
            .starts_with("rule 2 (issue type")
    );
    // A Bug that is also `ui`: the first rule in the list wins.
    let both = start(&w, agent, 4, Pick::Auto).await.run;
    assert_eq!(both.context_id, ui.context_id);
    assert_eq!(
        both.context_reason.as_deref(),
        Some(r#"rule 1 (label "UI")"#),
        "an existing context is used, not made again"
    );
    let core = start(&w, agent, 6, Pick::Auto).await.run;
    assert_eq!(
        context_name(&w, core.context_id).await.as_deref(),
        Some("Core")
    );
    // No rule matches: the default.
    let plain = start(&w, agent, 5, Pick::Auto).await.run;
    assert_eq!(
        context_name(&w, plain.context_id).await.as_deref(),
        Some("Triage")
    );
    assert!(
        plain
            .context_reason
            .as_deref()
            .unwrap()
            .starts_with("default context")
    );
    assert_eq!(plain.context_name.as_deref(), Some("Triage"));

    // Without a default such an issue runs without a context, as before.
    set(&w, agent, vec![label_rule("ui", "Interface")], None).await;
    let none = start(&w, agent, 7, Pick::Auto).await.run;
    assert_eq!((none.context_id, none.context_reason), (None, None));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_name_nobody_made_is_created_empty_by_the_rule_once() {
    let w = with_issues().await;
    let agent = w.builder.0;
    set(&w, agent, vec![label_rule("ui", "Interface")], None).await;
    let run = start(&w, agent, 2, Pick::Auto).await.run;
    let id = run.context_id.unwrap();
    let made = context_of(&w, id).await;
    assert!(made.created_by_rule);
    assert_eq!(made.instructions, "");
    assert_eq!(
        made.created_by.id, w.builder.1,
        "recorded as the agent's own"
    );
    let events: Vec<_> = context_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "agent_context.created")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["by_rule"], true);
    assert_eq!(events[0].payload["name"], "Interface");
    assert_eq!(events[0].payload["instructions_chars"], 0);

    // A context a person made first is not marked.
    let by_hand = make(&w, agent, "Core").await;
    assert!(!by_hand.created_by_rule);
    set(&w, agent, vec![label_rule("core", "core")], None).await;
    let core = start(&w, agent, 6, Pick::Auto).await.run;
    assert_eq!(core.context_id, Some(by_hand.id), "case does not matter");
    checks_green(&w.store).await;
}

#[tokio::test]
async fn an_archived_context_named_by_a_rule_fails_the_run_and_comments_once() {
    let w = with_issues().await;
    let agent = w.builder.0;
    let ui = make(&w, agent, "Interface").await;
    let id = ui.id;
    w.store
        .write(move |tx| contexts::archive_context(tx, 30, &owner(), id))
        .await
        .unwrap();
    set(&w, agent, vec![label_rule("ui", "Interface")], None).await;
    let created = start(&w, agent, 2, Pick::Auto).await;
    assert_eq!(created.run.status, RunStatus::Failed);
    assert!(created.key.is_none(), "nothing starts, no key");
    assert_eq!(created.run.context_id, None);
    let error = created.run.error.unwrap();
    assert!(
        error.contains("rule 1") && error.contains("archived"),
        "{error}"
    );
    let comments: Vec<(i64, String)> = w
        .store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT author_id, body FROM comment c JOIN issue i ON i.id = c.issue_id
                 WHERE i.number = 2",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].0, w.builder.1, "from the agent");
    assert!(comments[0].1.contains("did not start") && comments[0].1.contains("archived"));
    // The other context was not used in its place, and none was made.
    let all = w
        .store
        .read(move |c| contexts::list_contexts(c, &owner(), agent, true))
        .await
        .unwrap();
    assert_eq!(all.len(), 1);

    // The same, chosen by a person, is an error and no run.
    let by_hand = w
        .store
        .write(move |tx| {
            create_run_choosing(
                tx,
                101,
                None,
                new_run(agent, 3),
                &Pick::Name("interface".into()),
            )
        })
        .await;
    assert!(matches!(
        rejection(by_hand.unwrap_err()),
        Rejection::Conflict(_)
    ));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_person_chooses_by_id_or_by_name_and_wins_over_the_rules() {
    let w = with_issues().await;
    let agent = w.builder.0;
    set(
        &w,
        agent,
        vec![label_rule("ui", "Interface")],
        Some("Triage"),
    )
    .await;
    let own = make(&w, agent, "Mine").await;

    let by_id = start(&w, agent, 2, Pick::Id(own.id)).await.run;
    assert_eq!(by_id.context_id, Some(own.id));
    assert_eq!(by_id.context_reason.as_deref(), Some("chosen by hand"));

    // By name: found without regard to case, else made (not by a rule).
    let found = start(&w, agent, 3, Pick::Name("mine".into())).await.run;
    assert_eq!(found.context_id, Some(own.id));
    let new = start(&w, agent, 4, Pick::Name("Brand new".into()))
        .await
        .run;
    let made = context_of(&w, new.context_id.unwrap()).await;
    assert_eq!(
        (made.name.as_str(), made.created_by_rule),
        ("Brand new", false)
    );
    assert_eq!(
        made.created_by.id, w.builder.1,
        "no person acted here, so the agent's user is the creator"
    );
    assert_eq!(
        new.context_reason.as_deref(),
        Some("chosen by hand; context created")
    );

    // A person who starts it is the creator.
    let by_member = w
        .store
        .write(move |tx| {
            create_run_choosing(
                tx,
                102,
                Some(2),
                new_run(agent, 5),
                &Pick::Name("Member's".into()),
            )
        })
        .await
        .unwrap()
        .run;
    assert_eq!(
        context_of(&w, by_member.context_id.unwrap())
            .await
            .created_by
            .id,
        2
    );

    // Another agent's context, or a bad name, is refused.
    let other = make(&w, w.coordinator.0, "Theirs").await;
    let foreign = w
        .store
        .write(move |tx| create_run_choosing(tx, 103, None, new_run(agent, 6), &Pick::Id(other.id)))
        .await;
    assert!(matches!(
        rejection(foreign.unwrap_err()),
        Rejection::Invalid(_)
    ));
    let blank = w
        .store
        .write(move |tx| {
            create_run_choosing(tx, 104, None, new_run(agent, 6), &Pick::Name("  ".into()))
        })
        .await;
    assert!(matches!(
        rejection(blank.unwrap_err()),
        Rejection::Invalid(_)
    ));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_single_context_agent_always_uses_its_one_context() {
    let w = with_issues().await;
    let agent = w.coordinator.0;
    w.store
        .write(move |tx| {
            agents::update_agent(
                tx,
                20,
                &owner(),
                agent,
                agents::AgentPatch {
                    context_mode: Some("single".into()),
                    ..agents::AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();

    // No rules: its context is made on first need, called `main`.
    let first = start(&w, agent, 2, Pick::Auto).await.run;
    let main = first.context_id.unwrap();
    assert_eq!(context_of(&w, main).await.name, "main");
    assert_eq!(
        first.context_reason.as_deref(),
        Some("single-context agent; context created")
    );

    // Rules naming other contexts are noted, not followed, and nothing is made.
    set(
        &w,
        agent,
        vec![label_rule("core", "Elsewhere")],
        Some("Other"),
    )
    .await;
    let again = start(&w, agent, 6, Pick::Auto).await.run;
    assert_eq!(again.context_id, Some(main));
    let why = again.context_reason.unwrap();
    assert!(
        why.starts_with("single-context agent (") && why.contains("Elsewhere"),
        "{why}"
    );
    let count = w
        .store
        .read(move |c| contexts::list_contexts(c, &owner(), agent, true))
        .await
        .unwrap()
        .len();
    assert_eq!(count, 1);

    // A person's pick of that same context is fine.
    let picked = start(&w, agent, 5, Pick::Id(main)).await.run;
    assert_eq!(picked.context_id, Some(main));

    // A single agent without a context yet takes the name the rule gives.
    let other = w.builder.0;
    w.store
        .write(move |tx| {
            agents::update_agent(
                tx,
                21,
                &owner(),
                other,
                agents::AgentPatch {
                    context_mode: Some("single".into()),
                    ..agents::AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    set(&w, other, vec![label_rule("ui", "Lead")], None).await;
    let lead = start(&w, other, 4, Pick::Auto).await.run;
    let lead = context_of(&w, lead.context_id.unwrap()).await;
    assert_eq!((lead.name.as_str(), lead.created_by_rule), ("Lead", true));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_rules_a_person_or_the_agent_itself_may_write() {
    let w = world().await;
    let (builder, builder_user) = w.builder;
    let (coordinator, coordinator_user) = w.coordinator;
    let rules = || Rules {
        rules: vec![label_rule("ui", "Interface")],
        default_context: Some("Triage".into()),
    };
    let write = |who: Principal, agent: i64, now: i64, rules: Rules| {
        let store = w.store.clone();
        async move {
            store
                .write(move |tx| set_rules(tx, now, &who, agent, rules))
                .await
        }
    };
    // An agent with the flag writes its own; without it, or for another, no.
    write(agent_principal(builder_user), builder, 40, rules())
        .await
        .unwrap();
    for refused in [
        write(agent_principal(coordinator_user), coordinator, 41, rules()).await,
        write(agent_principal(builder_user), coordinator, 42, rules()).await,
    ] {
        assert!(matches!(
            rejection(refused.unwrap_err()),
            Rejection::Forbidden(_)
        ));
    }
    let events = |store: Store| async move {
        store
            .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "agent.context_rules_changed")
            .collect::<Vec<_>>()
    };
    let logged = events(w.store.clone()).await;
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].entity_id, builder);
    assert_eq!(logged[0].actor, Some(builder_user));
    assert_eq!(logged[0].payload["rules"], 1);

    // The same again changes nothing and logs nothing.
    write(owner(), builder, 43, rules()).await.unwrap();
    assert_eq!(events(w.store.clone()).await.len(), 1);
    // A different list replaces the old one.
    write(
        member(),
        builder,
        44,
        Rules {
            rules: vec![type_rule("Task", "Core"), label_rule("ui", "Interface")],
            default_context: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(events(w.store.clone()).await.len(), 2);
    let stored = w
        .store
        .read(move |c| get_rules(c, &owner(), builder))
        .await
        .unwrap();
    assert_eq!(stored.rules.len(), 2);
    assert_eq!(stored.rules[0], type_rule("Task", "Core"));
    assert_eq!(stored.default_context, None);

    // Reading: the agent its own, not another's.
    let own = w
        .store
        .read(move |c| get_rules(c, &agent_principal(builder_user), builder))
        .await;
    assert!(own.is_ok());
    let other = w
        .store
        .read(move |c| get_rules(c, &agent_principal(builder_user), coordinator))
        .await;
    assert!(matches!(
        rejection(other.unwrap_err()),
        Rejection::Forbidden(_)
    ));

    // Bad input is refused: a blank name, too many rules, an unknown agent.
    for bad in [
        Rules {
            rules: vec![label_rule(" ", "x")],
            default_context: None,
        },
        Rules {
            rules: vec![label_rule("a", "x"); contexts::MAX_RULES + 1],
            default_context: None,
        },
        Rules {
            rules: vec![],
            default_context: Some("x".repeat(MAX_NAME_CHARS + 1)),
        },
    ] {
        let refused = write(owner(), builder, 45, bad).await;
        assert!(matches!(
            rejection(refused.unwrap_err()),
            Rejection::Invalid(_)
        ));
    }
    let missing = write(owner(), 9999, 46, rules()).await;
    assert!(matches!(
        rejection(missing.unwrap_err()),
        Rejection::NotFound(_)
    ));
    assert_eq!(
        events(w.store.clone()).await.len(),
        2,
        "refusals log nothing"
    );
    checks_green(&w.store).await;
}

#[test]
fn rules_are_read_from_json_with_only_known_kinds() {
    let rules: Rules = serde_json::from_str(
        r#"{"rules":[{"kind":"issue_type","value":"Bug","context":"Fixes"}],"default_context":"x"}"#,
    )
    .unwrap();
    assert_eq!(rules.rules[0].kind, RuleKind::IssueType);
    let bad =
        serde_json::from_str::<Rules>(r#"{"rules":[{"kind":"area","value":"a","context":"b"}]}"#);
    assert!(bad.is_err(), "area is not a kind");
}

#[tokio::test]
async fn the_stored_first_message_has_no_api_key_in_it() {
    let w = world().await;
    let agent = w.builder.0;
    let key = format!("aur_{}", "0123456789abcdef".repeat(4));
    let short = "aur_abc123 stays";
    let mut new = new_run(agent, 1);
    new.edited = true;
    new.template_source = Some("inline".into());
    new.message = Some(format!("use {key} and {key}, then {short}"));
    let run = w
        .store
        .write(move |tx| create_run_choosing(tx, 100, Some(1), new, &Pick::Auto))
        .await
        .unwrap()
        .run;
    let stored = w.store.read(move |c| get_run(c, run.id)).await.unwrap();
    assert_eq!(
        stored.message,
        "use aur_[redacted] and aur_[redacted], then aur_abc123 stays"
    );

    // A rendered message is stored the same way.
    let other = w.coordinator.0;
    w.store
        .write(|tx| {
            issues::create_issue(
                tx,
                9,
                "TRK",
                NewIssue {
                    title: "two".into(),
                    ..NewIssue::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    let rendered = start(&w, other, 2, Pick::Auto).await.run.id;
    let text = format!("text {key}");
    w.store
        .write(move |tx| set_message(tx, rendered, &text, "builtin", None))
        .await
        .unwrap();
    let stored = w.store.read(move |c| get_run(c, rendered)).await.unwrap();
    assert_eq!(stored.message, "text aur_[redacted]");
    assert!(!stored.message.contains("0123456789abcdef"));
}

#[tokio::test]
async fn a_context_waiting_run_from_a_rule_shows_the_busy_reason() {
    let w = with_issues().await;
    let agent = w.builder.0;
    set(&w, agent, vec![label_rule("ui", "Interface")], None).await;
    let first = start(&w, agent, 2, Pick::Auto).await.run;
    let second = start(&w, agent, 4, Pick::Auto).await.run;
    assert_eq!(first.context_id, second.context_id);
    assert_eq!(second.status, RunStatus::Queued);
    let queue = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    assert_eq!(queue.queued[0].reason, crate::runs::CONTEXT_BUSY);
}

#[tokio::test]
async fn migration_adds_rules_to_a_populated_version_twenty_five_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v25 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..25]).unwrap();
    assert_eq!(v25.schema_version(), 25);
    v25.close().await;
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner'),
                                                       (3, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 3, 'x', 1, 1);
         INSERT INTO agent_context (id, agent_id, name, created_by, created, updated, instructions_by)
             VALUES (1, 1, 'kept', 1, 1, 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, started, finished, context_id)
             VALUES (8, 1, 1, 1, 'manual', 'succeeded', 'old', 'again', 13, 14, 20, 1);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let run = store.read(|c| get_run(c, 8)).await.unwrap().run;
    assert_eq!(run.context_id, Some(1));
    assert_eq!(run.context_reason, None);
    assert_eq!(run.context_name.as_deref(), Some("kept"));
    let kept = store
        .read(|c| contexts::context_config(c, 1))
        .await
        .unwrap();
    assert!(!kept.created_by_rule);
    let rules = store.read(|c| get_rules(c, &owner(), 1)).await.unwrap();
    assert_eq!(
        rules,
        Rules {
            rules: vec![],
            default_context: None
        }
    );
}

#[tokio::test]
async fn a_backup_holds_the_rules() {
    let w = with_issues().await;
    let agent = w.builder.0;
    set(
        &w,
        agent,
        vec![label_rule("ui", "Interface")],
        Some("Triage"),
    )
    .await;
    let backups = w._dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let (path, manifest) = crate::snapshot::take(&w._dir.path().join("test.db"), &backups).unwrap();
    assert_eq!(manifest.tables.get("agent_context_rule"), Some(&1));
    crate::snapshot::verify(&path).unwrap();
    let copy = rusqlite::Connection::open(path.join("aurora.db")).unwrap();
    let (rules, default): (i64, Option<String>) = copy
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_context_rule), default_context FROM agent
             WHERE id = ?1",
            [agent],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((rules, default.as_deref()), (1, Some("Triage")));
}
