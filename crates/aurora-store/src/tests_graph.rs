//! The dependency graph: layers, ready marking, filters, cycles.

use crate::Store;
use crate::graph::{self, GraphFilter};
use crate::initiatives::{self, NewInitiative};
use crate::projects::StateType;
use crate::tests_support::issues::{MoveTarget, NewIssue, archive_issue, create_issue, move_issue};
use crate::tests_support::links::{self, LinkKind};
use crate::tests_support::projects::{create_issue_type, create_project};

struct Setup {
    _dir: tempfile::TempDir,
    store: Store,
    /// backlog, todo, in progress, done, canceled
    columns: Vec<i64>,
}

async fn setup(count: i64) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let columns = store
        .write(move |tx| {
            let project = create_project(tx, 1, "TRK", "Tracker", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            for n in 1..=count {
                create_issue(
                    tx,
                    10 + n,
                    "TRK",
                    NewIssue {
                        title: format!("Issue {n}"),
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok(project.columns.iter().map(|c| c.id).collect::<Vec<_>>())
        })
        .await
        .unwrap();
    Setup {
        _dir: dir,
        store,
        columns,
    }
}

impl Setup {
    async fn block(&self, from: i64, to: i64) {
        self.store
            .write(move |tx| links::add_link(tx, 100, "TRK", from, to, LinkKind::Blocks))
            .await
            .unwrap();
    }

    /// A link the write path would refuse, as an import could leave.
    async fn raw_block(&self, from: i64, to: i64) {
        self.store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO issue_link (from_issue_id, to_issue_id, kind, created)
                     SELECT a.id, b.id, 'blocks', 1 FROM issue a, issue b
                     WHERE a.number = ?1 AND b.number = ?2 AND a.project_id = b.project_id",
                    [from, to],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn mv(&self, number: i64, column: usize) {
        let column_id = self.columns[column];
        self.store
            .write(move |tx| {
                move_issue(
                    tx,
                    300,
                    "TRK",
                    number,
                    MoveTarget {
                        column_id,
                        ..MoveTarget::default()
                    },
                )
            })
            .await
            .unwrap();
    }

    async fn graph(&self, filter: GraphFilter) -> graph::Graph {
        self.store
            .read(move |c| graph::dependency_graph(c, "TRK", &filter))
            .await
            .unwrap()
    }
}

fn layers(g: &graph::Graph) -> Vec<(i64, usize)> {
    g.nodes.iter().map(|n| (n.number, n.layer)).collect()
}

fn ready(g: &graph::Graph) -> Vec<i64> {
    g.nodes
        .iter()
        .filter(|n| n.ready)
        .map(|n| n.number)
        .collect()
}

#[tokio::test]
async fn an_empty_project_has_an_empty_graph() {
    let s = setup(0).await;
    let g = s.graph(GraphFilter::default()).await;
    assert!(g.nodes.is_empty() && g.edges.is_empty() && g.cycles.is_empty());
    assert!(!g.truncated);
}

#[tokio::test]
async fn blockers_sit_in_earlier_layers_than_what_they_block() {
    let s = setup(5).await;
    s.block(1, 2).await;
    s.block(2, 4).await;
    s.block(1, 3).await;
    s.block(3, 4).await;
    s.block(1, 4).await;
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(layers(&g), vec![(1, 0), (2, 1), (3, 1), (4, 2), (5, 0)]);
    assert_eq!(g.edges.len(), 5);
    for edge in &g.edges {
        let at = |n: i64| g.nodes.iter().find(|x| x.number == n).unwrap().layer;
        assert!(at(edge.from) < at(edge.to), "{edge:?}");
    }
    assert!(g.cycles.is_empty());
}

#[tokio::test]
async fn ready_means_not_started_with_every_blocker_closed() {
    let s = setup(5).await;
    s.block(1, 2).await;
    s.block(2, 3).await;
    s.block(4, 3).await;
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(ready(&g), vec![1, 4, 5]);

    s.mv(1, 3).await; // done
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(ready(&g), vec![2, 4, 5]);

    s.mv(4, 4).await; // a canceled blocker holds nothing back
    s.mv(2, 2).await; // started is not "ready to start"
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(ready(&g), vec![5]);
    s.mv(2, 3).await;
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(ready(&g), vec![3, 5]);
    let state = |n: i64| g.nodes.iter().find(|x| x.number == n).unwrap().state_type;
    assert_eq!(state(1), StateType::Completed);
    assert_eq!(state(4), StateType::Canceled);
}

#[tokio::test]
async fn a_filter_never_makes_a_blocked_issue_look_ready() {
    let s = setup(3).await;
    s.block(1, 2).await;
    let g = s
        .graph(GraphFilter {
            text: Some("issue 2".into()),
            ..GraphFilter::default()
        })
        .await;
    assert_eq!(layers(&g), vec![(2, 0)]);
    assert!(g.edges.is_empty());
    assert!(ready(&g).is_empty());
}

#[tokio::test]
async fn filters_by_open_state_text_and_initiative_and_skips_archived() {
    let s = setup(4).await;
    s.block(1, 2).await;
    s.mv(1, 3).await;
    let initiative = s
        .store
        .write(|tx| {
            let actor = crate::tests_support::test_actor(tx);
            let view = initiatives::create_initiative(
                tx,
                50,
                &actor,
                "TRK",
                NewInitiative {
                    name: "Launch".into(),
                    description: None,
                    status: None,
                    target_date: None,
                },
            )?;
            tx.execute(
                "UPDATE issue SET initiative_id = ?1 WHERE number IN (2, 3)",
                [view.initiative.id],
            )?;
            archive_issue(tx, 60, "TRK", 4)?;
            Ok(view.initiative.id)
        })
        .await
        .unwrap();
    let all = s.graph(GraphFilter::default()).await;
    assert_eq!(all.nodes.len(), 3, "archived issue 4 is left out");

    let open = s
        .graph(GraphFilter {
            open_only: true,
            ..GraphFilter::default()
        })
        .await;
    assert_eq!(layers(&open), vec![(2, 0), (3, 0)]);
    assert_eq!(ready(&open), vec![2, 3]);

    let text = s
        .graph(GraphFilter {
            text: Some("TRK-3".into()),
            ..GraphFilter::default()
        })
        .await;
    assert_eq!(layers(&text), vec![(3, 0)]);

    let scoped = s
        .graph(GraphFilter {
            initiative: Some(initiative),
            ..GraphFilter::default()
        })
        .await;
    assert_eq!(layers(&scoped), vec![(2, 0), (3, 0)]);
}

#[tokio::test]
async fn a_cycle_is_reported_and_does_not_break_the_layers() {
    let s = setup(5).await;
    s.block(1, 2).await;
    s.raw_block(2, 3).await;
    s.raw_block(3, 4).await;
    s.raw_block(4, 2).await;
    s.block(4, 5).await;
    let g = s.graph(GraphFilter::default()).await;
    assert_eq!(g.cycles, vec![vec![2, 3, 4]]);
    assert_eq!(layers(&g), vec![(1, 0), (2, 1), (3, 1), (4, 1), (5, 2)]);
    assert_eq!(g.nodes.iter().filter(|n| n.cyclic).count(), 3);
    assert_eq!(ready(&g), vec![1]);
}

#[tokio::test]
async fn a_node_carries_its_column_and_assignee() {
    let s = setup(2).await;
    s.store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind) VALUES (900, 'Alex Kim', 'human'), (901, 'bot', 'agent')",
                [],
            )?;
            tx.execute("UPDATE issue SET assignee_id = 900 WHERE number = 1", [])?;
            tx.execute("UPDATE issue SET assignee_id = 901 WHERE number = 2", [])?;
            Ok(())
        })
        .await
        .unwrap();
    s.mv(2, 2).await;
    let g = s.graph(GraphFilter::default()).await;
    let one = &g.nodes[0];
    assert_eq!(one.column, "Backlog");
    let person = one.assignee.as_ref().unwrap();
    assert_eq!((person.name.as_str(), person.agent), ("Alex Kim", false));
    let two = &g.nodes[1];
    assert_eq!(two.state_type, StateType::Started);
    assert!(two.assignee.as_ref().unwrap().agent);
}

#[tokio::test]
async fn an_unknown_project_is_refused() {
    let s = setup(0).await;
    let result = s
        .store
        .read(|c| graph::dependency_graph(c, "NOPE", &GraphFilter::default()))
        .await;
    assert!(result.is_err());
}
