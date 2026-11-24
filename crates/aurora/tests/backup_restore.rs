//! `aurora backup` and `aurora restore` (TRK-28): a backup taken while the
//! store is open and being written to restores on a clean location with the
//! same row counts, through the real binary.

use std::path::Path;
use std::process::Command;

use aurora_store::auth;
use aurora_store::snapshot::{self, MANIFEST};
use aurora_store::{Store, now_millis};

fn aurora(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_aurora"))
        .args(args)
        .output()
        .unwrap()
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn count(db: &Path, table: &'static str) -> i64 {
    let store = Store::open(db).unwrap();
    let n = store
        .read(move |c| Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?))
        .await
        .unwrap();
    store.close().await;
    n
}

#[tokio::test]
async fn backup_beside_a_live_store_restores_on_a_clean_machine() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("live");
    std::fs::create_dir_all(data.join("transcripts")).unwrap();
    std::fs::write(data.join("transcripts").join("7.log"), "line\n").unwrap();
    let db = data.join("aurora.db");

    let store = Store::open(&db).unwrap();
    let hash = auth::hash_password("a long enough password").unwrap();
    store
        .write(move |tx| auth::create_owner(tx, now_millis(), "Ada", &hash).map(|_| ()))
        .await
        .unwrap();

    // The store stays open (the server is "running") while the command runs.
    let backups = dir.path().join("backups");
    let out = aurora(&[
        "backup",
        "--db",
        db.to_str().unwrap(),
        "--to",
        backups.to_str().unwrap(),
        "--keep",
        "3",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let folder = snapshot::list(&backups).pop().expect("a backup was made");
    assert!(folder.join(MANIFEST).is_file());

    store.close().await;

    let target = dir.path().join("fresh").join("aurora.db");
    let out = aurora(&[
        "restore",
        folder.to_str().unwrap(),
        "--db",
        target.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(count(&target, "user").await, 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("fresh/transcripts/7.log")).unwrap(),
        "line\n"
    );
    assert!(
        snapshot::verify(&folder).is_ok(),
        "restoring leaves the backup intact"
    );

    // A second restore onto the same place is refused and changes nothing.
    let out = aurora(&[
        "restore",
        folder.to_str().unwrap(),
        "--db",
        target.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(text(&out).contains("already exists"), "{}", text(&out));
}
