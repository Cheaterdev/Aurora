//! `aurora backup`, `aurora restore` and `aurora recover`, through the real
//! binary: a backup taken while the store is open restores on a clean location
//! with the same row counts; the process is killed in the middle of a backup and
//! of a restore; the scheduled backup and the restore drill run inside a live
//! server; recovery picks the newest backup that still verifies.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aurora_store::snapshot::{self, MANIFEST, VERIFIED};
use aurora_store::{Store, auth, default_backup_dir, now_millis};
use common::harness::{self, Server};

fn aurora(args: &[&str]) -> std::process::Output {
    aurora_armed(args, None)
}

/// Runs the command with a failpoint armed (or none).
fn aurora_armed(args: &[&str], failpoint: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aurora"));
    command.args(args).env_remove("AURORA_TEST_FAILPOINT");
    if let Some(spec) = failpoint {
        command.env("AURORA_TEST_FAILPOINT", spec);
    }
    command.output().unwrap()
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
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

/// A data folder with one owner (and so two users: the owner and their team) and one transcript,
/// the store closed.
async fn seeded(dir: &Path, name: &str) -> PathBuf {
    let data = dir.join(name);
    std::fs::create_dir_all(data.join("transcripts")).unwrap();
    std::fs::write(data.join("transcripts").join("7.log"), "line\n").unwrap();
    let db = data.join("aurora.db");
    let store = Store::open(&db).unwrap();
    let hash = auth::hash_password("a long enough password").unwrap();
    store
        .write(move |tx| auth::create_owner(tx, now_millis(), "Ada", &hash).map(|_| ()))
        .await
        .unwrap();
    store.close().await;
    db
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
    let out = aurora(&["backup", "--db", s(&db), "--to", s(&backups), "--keep", "3"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("verified"), "{}", text(&out));
    let folder = snapshot::list(&backups).pop().expect("a backup was made");
    assert!(folder.join(MANIFEST).is_file());
    assert!(snapshot::verification(&folder).unwrap().verified);

    store.close().await;

    let target = dir.path().join("fresh").join("aurora.db");
    let out = aurora(&["restore", s(&folder), "--db", s(&target)]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(count(&target, "user").await, 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("fresh/transcripts/7.log")).unwrap(),
        "line\n"
    );
    assert!(
        snapshot::verify(&folder).is_ok(),
        "restoring leaves the backup intact"
    );

    // A second restore onto the same place is refused and changes nothing.
    let out = aurora(&["restore", s(&folder), "--db", s(&target)]);
    assert!(!out.status.success());
    assert!(text(&out).contains("already exists"), "{}", text(&out));
}

#[tokio::test]
async fn a_process_killed_in_the_middle_of_a_backup_leaves_nothing_a_restore_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded(dir.path(), "live").await;
    let backups = dir.path().join("backups");

    let out = aurora_armed(
        &["backup", "--db", s(&db), "--to", s(&backups)],
        Some("backup_mid_copy"),
    );
    assert!(!out.status.success(), "the process was killed");
    assert!(!text(&out).contains("written"), "{}", text(&out));

    assert!(snapshot::list(&backups).is_empty(), "no completed backup");
    let halves: Vec<PathBuf> = std::fs::read_dir(&backups)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(halves.len(), 1, "{halves:?}");
    let half = &halves[0];
    assert!(half.to_string_lossy().ends_with(".tmp"));
    assert!(half.join("aurora.db").is_file(), "the copy had started");
    assert!(!half.join(MANIFEST).exists());

    // Neither `restore` nor `recover` accepts it, and nothing is created.
    let target = dir.path().join("fresh").join("aurora.db");
    let out = aurora(&["restore", s(half), "--db", s(&target)]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!target.exists());
    let out = aurora(&["recover", "--db", s(&target), "--from", s(&backups)]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("no backup"), "{}", text(&out));
    assert!(!target.exists());

    // The next backup sweeps the leftover and is restorable.
    let out = aurora(&["backup", "--db", s(&db), "--to", s(&backups)]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!half.exists(), "the half backup was swept");
    let out = aurora(&["recover", "--db", s(&target), "--from", s(&backups)]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(count(&target, "user").await, 2);
}

#[tokio::test]
async fn a_process_killed_in_the_middle_of_a_restore_leaves_no_database_and_a_retry_works() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded(dir.path(), "live").await;
    let backups = dir.path().join("backups");
    let out = aurora(&["backup", "--db", s(&db), "--to", s(&backups)]);
    assert!(out.status.success(), "{}", text(&out));
    let folder = snapshot::list(&backups).pop().unwrap();

    let target = dir.path().join("fresh").join("aurora.db");
    let out = aurora_armed(
        &["restore", s(&folder), "--db", s(&target)],
        Some("restore_staged"),
    );
    assert!(!out.status.success(), "the process was killed");
    assert!(!target.exists(), "no database file after a half restore");
    assert!(
        !dir.path().join("fresh/transcripts").exists(),
        "no half data folder either"
    );
    assert!(snapshot::verify(&folder).is_ok(), "the backup is untouched");

    let out = aurora(&["restore", s(&folder), "--db", s(&target)]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(count(&target, "user").await, 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("fresh/transcripts/7.log")).unwrap(),
        "line\n"
    );
    let staging_left = std::fs::read_dir(dir.path().join("fresh"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("staging"));
    assert!(!staging_left, "the staging folder is gone");
}

#[tokio::test]
async fn recover_restores_the_newest_backup_that_still_verifies_and_says_how_old_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded(dir.path(), "live").await;
    let backups = dir.path().join("backups");
    for _ in 0..2 {
        let out = aurora(&["backup", "--db", s(&db), "--to", s(&backups)]);
        assert!(out.status.success(), "{}", text(&out));
    }
    let made = snapshot::list(&backups);
    assert_eq!(made.len(), 2);
    // The newest was good when taken (its marker says so) and rots afterwards.
    std::fs::write(made[1].join("files/transcripts/7.log"), "rotten").unwrap();
    assert!(snapshot::verification(&made[1]).unwrap().verified);

    let target = dir.path().join("fresh").join("aurora.db");
    let out = aurora(&["recover", "--db", s(&target), "--from", s(&backups)]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(&made[0].display().to_string()), "{said}");
    assert!(said.contains("The restored state is from 20"), "{said}");
    assert!(said.contains(" ago"), "{said}");
    assert_eq!(count(&target, "user").await, 2);

    // Everything damaged: nothing is restored.
    std::fs::write(made[0].join("files/transcripts/7.log"), "rotten").unwrap();
    let again = dir.path().join("again").join("aurora.db");
    let out = aurora(&["recover", "--db", s(&again), "--from", s(&backups)]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!again.exists());
}

#[tokio::test]
async fn recover_refuses_an_existing_database_and_force_moves_it_aside_without_deleting() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded(dir.path(), "live").await;
    let backups = default_backup_dir(&db);
    let out = aurora(&["backup", "--db", s(&db)]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(snapshot::list(&backups).len(), 1, "the default folder");
    let before = std::fs::read(&db).unwrap();

    // The database is damaged or outdated; recovery must not touch it unasked.
    let out = aurora(&["recover", "--db", s(&db)]);
    assert!(!out.status.success());
    assert!(text(&out).contains("already exists"), "{}", text(&out));
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(db.parent().unwrap().join("transcripts/7.log").is_file());

    let out = aurora(&["recover", "--db", s(&db), "--force"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("moved to"), "{said}");
    let aside = std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("replaced-"))
        .expect("the old files were moved aside")
        .path();
    assert_eq!(std::fs::read(aside.join("aurora.db")).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(aside.join("transcripts/7.log")).unwrap(),
        "line\n"
    );
    assert_eq!(count(&db, "user").await, 2);
}

fn wait_until(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < within, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn names(root: &Path) -> Vec<String> {
    snapshot::list(root)
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_live_server_backs_up_on_schedule_verifies_prunes_and_drills() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("live");
    std::fs::create_dir_all(data.join("transcripts")).unwrap();
    std::fs::write(data.join("transcripts").join("7.log"), "line\n").unwrap();
    let db = data.join("aurora.db");
    harness::bootstrap(&db);
    let backups = default_backup_dir(&db);

    let mut server = Server::spawn_with(
        &db,
        None,
        &[
            ("AURORA_BACKUP_EVERY_SECS", "1"),
            ("AURORA_BACKUP_KEEP", "2"),
            ("AURORA_DRILL_EVERY_SECS", "1"),
        ],
    );
    server.wait_ready(Duration::from_secs(30)).unwrap();

    // Backups keep coming, one at a time, and only the newest two stay.
    let mut seen = std::collections::BTreeSet::new();
    wait_until("three scheduled backups", Duration::from_secs(60), || {
        let now = names(&backups);
        assert!(now.len() <= 3, "retention keeps the folder small: {now:?}");
        seen.extend(now);
        seen.len() >= 3
    });
    for folder in snapshot::list(&backups) {
        // The server keeps pruning while this loop runs: a folder that is
        // gone by now was pruned, not broken.
        if !folder.exists() {
            continue;
        }
        let checked = || {
            let marker = snapshot::verification(&folder).ok_or("not marked")?;
            if !marker.verified || !folder.join(VERIFIED).is_file() {
                return Err("not verified");
            }
            snapshot::verify(&folder).map_err(|_| "does not verify")
        };
        // A prune removes a folder file by file, so a failing check is only
        // a real failure if the folder is still there a moment later.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match checked() {
                Ok(_) => break,
                Err(_) if !folder.exists() => break,
                Err(why) if std::time::Instant::now() > deadline => {
                    panic!("{}: {why}", folder.display())
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    // The drill ran against a backup and said so in the log of events.
    let drills = || {
        harness::count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'backup.drill_passed'",
        )
    };
    wait_until("a passed drill", Duration::from_secs(60), || drills() >= 1);
    assert_eq!(
        harness::count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind IN ('backup.failed', 'backup.drill_failed')"
        ),
        0,
        "{}",
        server.log_text()
    );
    assert!(server.log_text().contains("restore drill passed"));
    let scratch = std::fs::read_dir(&backups)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("aurora-drill-"))
        .count();
    assert!(scratch <= 1, "at most the drill in progress");

    server.kill();
    // The events the timers wrote are ones the event replay understands.
    harness::assert_checks_green(&db, "after the scheduled backups and drills");
}

#[test]
fn a_failing_scheduled_backup_is_loud_and_leaves_an_event_without_paths() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("live");
    std::fs::create_dir_all(&data).unwrap();
    let db = data.join("aurora.db");
    harness::bootstrap(&db);
    // A file where the backup folder should be: every backup fails.
    let blocked = data.join("not-a-folder");
    std::fs::write(&blocked, "in the way").unwrap();

    let mut server = Server::spawn_with(
        &db,
        None,
        &[
            ("AURORA_BACKUP_EVERY_SECS", "1"),
            ("AURORA_BACKUP_DIR", s(&blocked)),
            ("AURORA_DRILL_EVERY_HOURS", "0"),
        ],
    );
    server.wait_ready(Duration::from_secs(30)).unwrap();
    wait_until("a failed-backup event", Duration::from_secs(60), || {
        harness::count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'backup.failed'",
        ) >= 1
    });
    let log = server.log_text();
    assert!(log.contains("scheduled backup failed"), "{log}");
    assert!(log.contains("ERROR"), "{log}");

    let payload = {
        let conn = aurora_store::rusqlite::Connection::open_with_flags(
            &db,
            aurora_store::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT payload_json FROM event WHERE kind = 'backup.failed' ORDER BY id LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert!(
        !payload.contains(&data.display().to_string().replace('\\', "\\\\")),
        "the event must not carry the data folder: {payload}"
    );
    assert!(payload.contains("<backups>"), "{payload}");
    // The server is still up.
    assert!(server.wait_exit(Duration::from_millis(100)).is_none());
    server.kill();
    harness::assert_checks_green(&db, "after failed scheduled backups");
}
