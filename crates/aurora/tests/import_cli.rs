//! `aurora import` as a person runs it: the binary, a data file and a bundle.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

#[test]
fn the_documented_example_is_a_valid_bundle() {
    let example = DOCS
        .split("```json")
        .last()
        .and_then(|rest| rest.split("```").next())
        .unwrap();
    aurora_store::import::parse(example).unwrap();
}
