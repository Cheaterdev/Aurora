//! `aurora import` as a person runs it: the binary, a data file and a bundle.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use aurora_store::{Store, default_backup_dir, marker_path};

const SAMPLE: &str = include_str!("../../aurora-store/src/import/sample.json");
const DOCS: &str = include_str!("../../../docs/import.md");

struct World {
    dir: tempfile::TempDir,
    db: PathBuf,
    bundle: PathBuf,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("aurora.db");
    Store::open(&db).unwrap().close().await;
    let bundle = dir.path().join("bundle.json");
    std::fs::write(&bundle, SAMPLE).unwrap();
    World { dir, db, bundle }
}

fn aurora(db: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aurora"));
    for (name, _) in std::env::vars() {
        if name.starts_with("AURORA_") {
            command.env_remove(name);
        }
    }
    command
        .arg("import")
        .args(args)
        .arg("--db")
        .arg(db)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn backups(db: &Path) -> usize {
    std::fs::read_dir(default_backup_dir(db)).map_or(0, Iterator::count)
}

#[tokio::test]
async fn dry_run_import_and_verify() {
    let w = world().await;
    let bundle = w.bundle.to_str().unwrap();

    let before = aurora(&w.db, &["--verify", bundle]);
    assert_eq!(before.status.code(), Some(2), "{}", text(&before));
    assert!(text(&before).contains("Missing issue numbers: 3, 12, 40"));

    let dry = aurora(&w.db, &[bundle, "--dry-run"]);
    assert!(dry.status.success(), "{}", text(&dry));
    assert!(text(&dry).contains("nothing was changed"));
    assert_eq!(backups(&w.db), 0);
    assert_eq!(aurora(&w.db, &["--verify", bundle]).status.code(), Some(2));

    let first = aurora(&w.db, &[bundle]);
    assert!(first.status.success(), "{}", text(&first));
    assert!(text(&first).contains("Backup written to"));
    assert!(text(&first).contains("Not imported:"));
    assert_eq!(backups(&w.db), 1);
    assert!(!marker_path(&w.db).exists());

    let verified = aurora(&w.db, &["--verify", bundle]);
    assert_eq!(verified.status.code(), Some(0), "{}", text(&verified));
    assert!(text(&verified).contains("The counts match."));

    let again = aurora(&w.db, &[bundle, "--no-backup"]);
    assert!(again.status.success(), "{}", text(&again));
    assert_eq!(backups(&w.db), 1);
    let (report, code) = aurora::check::execute(&w.db, false);
    assert_eq!(code, 0, "{report}");
}

#[tokio::test]
async fn a_held_data_file_is_refused() {
    let w = world().await;
    let store = Store::open(&w.db).unwrap();
    let bundle = w.bundle.to_str().unwrap();
    for args in [vec![bundle], vec!["--verify", bundle]] {
        let refused = aurora(&w.db, &args);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(text(&refused).contains("Stop the server"));
    }
    assert!(marker_path(&w.db).exists(), "the holder's marker stays");
    assert_eq!(backups(&w.db), 0);
    store.close().await;
}

#[tokio::test]
async fn bad_input_changes_nothing() {
    let w = world().await;
    let bundle = w.bundle.to_str().unwrap();

    let missing = w.dir.path().join("absent.db");
    let refused = aurora(&missing, &[bundle]);
    assert!(text(&refused).contains("no such database file"));
    assert!(!missing.exists());

    std::fs::write(&w.bundle, "{}").unwrap();
    let refused = aurora(&w.db, &[bundle]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        text(&refused).contains("format must be"),
        "{}",
        text(&refused)
    );
    assert_eq!(backups(&w.db), 0);
    assert!(!marker_path(&w.db).exists());

    std::fs::write(&w.bundle, SAMPLE).unwrap();
    let map = w.dir.path().join("users.json");
    std::fs::write(&map, r#"{ "Ada Source": "nobody" }"#).unwrap();
    let refused = aurora(&w.db, &[bundle, "--map-users", map.to_str().unwrap()]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        text(&refused).contains("nothing was imported"),
        "{}",
        text(&refused)
    );
    assert!(!marker_path(&w.db).exists());
    assert_eq!(aurora(&w.db, &["--verify", bundle]).status.code(), Some(2));
}

const MANY: i64 = 400;

/// The sample's project with enough issues that an import takes a while.
fn large_bundle() -> String {
    let mut bundle: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
    let issues: Vec<_> = (1..=MANY)
        .map(|n| {
            serde_json::json!({
                "id": format!("i{n}"), "number": n, "title": format!("Issue {n}"),
                "type": "t1", "column": "c1", "created": 1000, "updated": 1000
            })
        })
        .collect();
    let comments: Vec<_> = (1..=MANY)
        .map(|n| {
            serde_json::json!({
                "id": format!("m{n}"), "issue": n, "author": "Someone", "body": "Noted.",
                "created": 1000
            })
        })
        .collect();
    bundle["initiatives"] = serde_json::json!([]);
    bundle["issues"] = issues.into();
    bundle["comments"] = comments.into();
    bundle["links"] = serde_json::json!([{ "kind": "blocks", "from": 1, "to": MANY }]);
    bundle["documents"] = serde_json::json!([]);
    bundle["attachments"] = serde_json::json!([]);
    bundle.to_string()
}

fn import_command(w: &World) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aurora"));
    for (name, _) in std::env::vars() {
        if name.starts_with("AURORA_") {
            command.env_remove(name);
        }
    }
    command.arg("import").arg(&w.bundle).arg("--db").arg(&w.db);
    command
}

/// Starts the file once and closes it, which is the documented way out of a
/// crash, and returns whether the project is there. Anything between "not at
/// all" and "all of it" fails.
async fn recover(w: &World) -> bool {
    let store = Store::open(&w.db).unwrap();
    let found: (i64, i64, i64, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM project), (SELECT COUNT(*) FROM issue),
                        (SELECT COUNT(*) FROM comment), (SELECT COUNT(*) FROM import_source)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .await
        .unwrap();
    store.close().await;
    if found == (0, 0, 0, 0) {
        return false;
    }
    assert_eq!((found.0, found.1, found.2), (1, MANY, MANY));
    assert!(found.3 > 2 * MANY, "{found:?}");
    true
}

fn retry_completes(w: &World, was_there: bool) {
    let retry = import_command(w).arg("--no-backup").output().unwrap();
    assert!(retry.status.success(), "{}", text(&retry));
    let created = format!("{:14} {:>8}", "issue", if was_there { 0 } else { MANY });
    assert!(text(&retry).contains(&created), "{}", text(&retry));
    let bundle = w.bundle.to_str().unwrap();
    let verified = aurora(&w.db, &["--verify", bundle]);
    assert_eq!(verified.status.code(), Some(0), "{}", text(&verified));
    let (report, code) = aurora::check::execute(&w.db, false);
    assert_eq!(code, 0, "{report}");
}

#[tokio::test]
async fn an_import_killed_at_the_commit_is_all_or_nothing() {
    for (point, there) in [("before_commit", false), ("after_commit", true)] {
        let w = world().await;
        std::fs::write(&w.bundle, large_bundle()).unwrap();
        let killed = import_command(&w)
            .env("AURORA_TEST_FAILPOINT", point)
            .output()
            .unwrap();
        assert!(!killed.status.success(), "{point}: {}", text(&killed));
        assert!(!text(&killed).contains("Imported project"), "{point}");
        assert!(marker_path(&w.db).exists(), "{point}");
        assert_eq!(recover(&w).await, there, "{point}");
        retry_completes(&w, there);
    }
}

#[tokio::test]
async fn an_import_killed_from_outside_is_all_or_nothing() {
    let mut cut_short = 0;
    for delay in [0, 30, 120, 400] {
        let w = world().await;
        std::fs::write(&w.bundle, large_bundle()).unwrap();
        let mut child = import_command(&w)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The backup line comes just before the import's transaction.
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("Backup written to"), "{line:?}");
        std::thread::sleep(Duration::from_millis(delay));
        // Fails only if the import has already finished.
        let _ = child.kill();
        child.wait().unwrap();
        let there = recover(&w).await;
        cut_short += usize::from(!there);
        retry_completes(&w, there);
    }
    assert!(cut_short > 0, "no kill landed before the commit");
}

#[test]
fn the_documented_example_is_a_valid_bundle() {
    let example = DOCS
        .split("```json")
        .last()
        .and_then(|rest| rest.split("```").next())
        .unwrap();
    aurora_store::import::parse(example).unwrap();
}
