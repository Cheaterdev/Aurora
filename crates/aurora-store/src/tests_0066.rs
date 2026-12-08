//! Migration 0066: what a run is doing, kept on the run as the runner reads it.

use crate::run_list::{self, Filter};
use crate::runs::{self, MAX_PLAN_STEPS, PlanStep, Progress, get_run};
use crate::tests_0019::{started, world};

fn step(text: &str, status: &str) -> PlanStep {
    PlanStep {
        text: text.into(),
        status: status.into(),
    }
}

#[tokio::test]
async fn a_new_run_has_no_progress_and_a_recorded_one_reads_back() {
    let (_dir, store, bot, _) = world().await;
    let run = started(&store, bot, "TRK", 1).await;
    let fresh = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(fresh.progress, Progress::default());

    let progress = Progress {
        plan: Some(vec![
            step("Read", "completed"),
            step("Write", "in_progress"),
        ]),
        lines_added: 12,
        lines_removed: 3,
        files_edited: 2,
        activity: Some("Ran cargo test".into()),
    };
    let kept = progress.clone();
    let changed = store
        .write(move |tx| runs::record_progress(tx, run, &kept))
        .await
        .unwrap();
    assert!(changed);
    let again = progress.clone();
    let changed = store
        .write(move |tx| runs::record_progress(tx, run, &again))
        .await
        .unwrap();
    assert!(!changed, "the same progress twice changes nothing");

    let read = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(read.progress, progress);
    assert_eq!(read.progress.plan_place(), Some((2, 2)));
    let listing = store
        .read(|c| run_list::list(c, &Filter::default(), 1, None))
        .await
        .unwrap();
    assert_eq!(listing.rows[0].progress, progress);
    store.close().await;
}

#[tokio::test]
async fn progress_is_kept_within_bounds() {
    let (_dir, store, bot, _) = world().await;
    let run = started(&store, bot, "TRK", 1).await;
    let progress = Progress {
        plan: Some(
            (0..MAX_PLAN_STEPS + 5)
                .map(|i| step(&"x".repeat(500 + i), "odd"))
                .collect(),
        ),
        lines_added: -4,
        activity: Some("  ".into()),
        ..Progress::default()
    };
    store
        .write(move |tx| runs::record_progress(tx, run, &progress))
        .await
        .unwrap();
    let read = store.read(move |c| get_run(c, run)).await.unwrap().run;
    let plan = read.progress.plan.expect("a plan");
    assert_eq!(plan.len(), MAX_PLAN_STEPS);
    assert!(
        plan.iter()
            .all(|s| s.status == "pending" && s.text.chars().count() <= 201)
    );
    assert_eq!(read.progress.lines_added, 0);
    assert_eq!(read.progress.activity, None);
    store.close().await;
}
