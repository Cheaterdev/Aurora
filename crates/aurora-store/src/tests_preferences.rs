//! The theme a user chose: the migration on a database that already has users,
//! the default, refusals, and one event per change.

use rusqlite::Connection;

use crate::migrations::MIGRATIONS;
use crate::preferences::{
    Accent, Appearance, AppearanceChange, Board, BoardView, Theme, appearance, board,
    set_appearance, set_board, set_theme, theme,
};
use crate::{OpenOptions, Rejection, Store, StoreError, snapshot};

async fn changes(store: &Store) -> Vec<(i64, i64, String)> {
    store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT actor_id, entity_id, payload_json FROM event
                 WHERE kind = 'user.preference_changed' ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_populated_version_35_database_gives_every_user_the_automatic_theme() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..35]).unwrap();
    assert_eq!(old.schema_version(), 35);
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES
             (1, 'Owner', 'human', 'owner'), (2, 'bot', 'agent', 'agent');",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert!(store.schema_version() >= 36);
    for user in [1, 2] {
        let got = store.read(move |c| theme(c, user)).await.unwrap();
        assert_eq!(got, Theme::Auto);
    }
    store
        .write(|tx| set_theme(tx, 5, 1, "aurora"))
        .await
        .unwrap();
    store.close().await;

    // The choice is in the data file.
    let store = Store::open(&path).unwrap();
    let got = store.read(|c| theme(c, 1)).await.unwrap();
    assert_eq!(got, Theme::Aurora);
    let other = store.read(|c| theme(c, 2)).await.unwrap();
    assert_eq!(other, Theme::Auto, "a choice is the user's own");
    store.close().await;
}

#[tokio::test]
async fn a_populated_version_63_database_keeps_themes_and_gains_the_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..63]).unwrap();
    assert_eq!(old.schema_version(), 63);
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'Owner', 'human', 'owner');
         INSERT INTO user_preference (user_id, theme) VALUES (1, 'aurora');",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    let got = store.read(|c| appearance(c, 1)).await.unwrap();
    assert_eq!(
        got,
        Appearance {
            theme: Theme::Aurora,
            accent: Accent::Iris,
            glass: true,
        }
    );
    store.close().await;
}

#[tokio::test]
async fn every_theme_and_accent_is_stored_with_one_event_of_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'o', 'human', 'owner')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // The schema's lists and the code's lists agree.
    for theme in Theme::ALL {
        for accent in Accent::ALL {
            let stored = store
                .write(move |tx| {
                    let change = AppearanceChange {
                        theme: Some(theme.as_str()),
                        accent: Some(accent.as_str()),
                        glass: None,
                    };
                    set_appearance(tx, 1, 1, change)
                })
                .await
                .unwrap();
            assert_eq!((stored.theme, stored.accent), (theme, accent));
        }
    }
    let before = changes(&store).await.len();
    let off = AppearanceChange {
        glass: Some(false),
        ..Default::default()
    };
    for _ in 0..2 {
        store
            .write(move |tx| set_appearance(tx, 2, 1, off))
            .await
            .unwrap();
    }
    let got = changes(&store).await;
    assert_eq!(got.len(), before + 1);
    assert_eq!(got.last().unwrap().2, r#"{"glass":false}"#);

    // One bad value refuses the whole change.
    let err = store
        .write(|tx| {
            let change = AppearanceChange {
                theme: Some("light"),
                accent: Some("neon"),
                glass: Some(true),
            };
            set_appearance(tx, 3, 1, change)
        })
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Rejected(Rejection::Invalid(_))));
    store.close().await;

    let store = Store::open(&path).unwrap();
    let got = store.read(|c| appearance(c, 1)).await.unwrap();
    assert_eq!(
        got,
        Appearance {
            theme: Theme::Graphite,
            accent: Accent::Pearl,
            glass: false,
        }
    );
    assert_eq!(changes(&store).await.len(), before + 1);
    store.close().await;
}

#[tokio::test]
async fn the_board_choices_survive_a_restart_and_leave_the_look_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'o', 'human', 'owner'),
                     (2, 'm', 'human', 'member')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let look = store.read(|c| appearance(c, 1)).await.unwrap();
    for _ in 0..2 {
        store
            .write(|tx| set_board(tx, 1, 1, Some("compact"), Some(true)))
            .await
            .unwrap();
    }
    let got = changes(&store).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].2, r#"{"board_view":"compact","task_cards":true}"#);
    assert_eq!(store.read(|c| appearance(c, 1)).await.unwrap(), look);
    let refused = store
        .write(|tx| set_board(tx, 1, 1, Some("huge"), None))
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::Rejected(Rejection::Invalid(_)))
    ));
    store.close().await;

    let store = Store::open(&path).unwrap();
    let kept = store.read(|c| board(c, 1)).await.unwrap();
    assert_eq!((kept.view, kept.task_cards), (BoardView::Compact, true));
    let other = store.read(|c| board(c, 2)).await.unwrap();
    assert_eq!(other, Board::default(), "a choice is the user's own");
    store.close().await;
}

#[tokio::test]
async fn a_backup_counts_the_preference_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'o', 'human', 'owner')",
                [],
            )?;
            set_theme(tx, 1, 1, "aurora")
        })
        .await
        .unwrap();
    let (copy, manifest) = snapshot::take(&path, &dir.path().join("backups")).unwrap();
    assert_eq!(manifest.tables.get("user_preference"), Some(&1));
    snapshot::verify(&copy).unwrap();
    store.close().await;
}

#[tokio::test]
async fn each_change_has_one_event_and_an_unchanged_choice_has_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (7, 'mia', 'human', 'member')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // The default is already in effect: nothing to write.
    store.write(|tx| set_theme(tx, 1, 7, "auto")).await.unwrap();
    assert!(changes(&store).await.is_empty());

    for choice in ["dark", "dark", "light", "auto"] {
        let stored = store
            .write(move |tx| set_theme(tx, 2, 7, choice))
            .await
            .unwrap();
        assert_eq!(stored.as_str(), choice);
    }
    let got = changes(&store).await;
    let expected: Vec<_> = ["dark", "light", "auto"]
        .iter()
        .map(|theme| (7, 7, format!(r#"{{"theme":"{theme}"}}"#)))
        .collect();
    assert_eq!(got, expected);
    store.close().await;
}

#[tokio::test]
async fn an_unknown_theme_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'o', 'human', 'owner')",
                [],
            )?;
            set_theme(tx, 1, 1, "dark")
        })
        .await
        .unwrap();
    for bad in ["", "Aurora", "neon", "dark "] {
        let err: StoreError = store
            .write(move |tx| set_theme(tx, 2, 1, bad))
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::Rejected(Rejection::Invalid(_))),
            "{bad:?}"
        );
    }
    let got = store.read(|c| theme(c, 1)).await.unwrap();
    assert_eq!(got, Theme::Dark);
    assert_eq!(changes(&store).await.len(), 1);
    store.close().await;
}
