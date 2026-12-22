//! A crash while an inbox choice is written leaves all of it or none of it:
//! the stored choice, its history entry and its event go together, and a
//! retry with the same request id after the restart applies once. Real
//! binary, killed at the store's commit failpoints during a form post.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::{Store, issues, projects};
use serde_json::json;

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count};

const READY: Duration = Duration::from_secs(60);
const DIES: Duration = Duration::from_secs(30);
const REQUEST: &str = "inbox-crash-assign-1";

/// A data file with the owner signed in and card DEMO-1 ready for
/// confirmation; returns it and the owner's session cookie.
fn prepare(dir: &Path) -> (PathBuf, String) {
    let db = dir.join("test.db");
    bootstrap(&db);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    let token = runtime.block_on(async {
        let store = Store::open(&db).expect("open");
        let token = store
            .write(|tx| {
                let now = aurora_store::now_millis();
                let owner = Principal {
                    user_id: 1,
                    role: Role::Owner,
                    scope: Scope::Write,
                };
                projects::create_project(tx, now - 1_000, &owner, "DEMO", "Demo", None)?;
                projects::create_issue_type(tx, now - 1_000, &owner, "DEMO", "Task")?;
                let new = serde_json::from_value(json!({"title": "card 1"}))?;
                issues::create_issue(tx, now - 1_000, &owner, "DEMO", new)?;
                tx.execute(
                    "INSERT INTO issue_confirmation (issue_id, state, note, changed)
                     SELECT id, 'ready', 'look', ?1 FROM issue WHERE number = 1",
                    [now - 500],
                )?;
                Ok(aurora_store::auth::open_session(tx, now, 1)?.token)
            })
            .await
            .expect("prepared");
        store.close().await;
        token
    });
    (db, format!("aurora_session={token}"))
}

/// Posts the assignment form; `Err` when the server died before answering.
fn assign(addr: &str, cookie: &str) -> std::io::Result<u16> {
    let body = format!("project=DEMO&subject=card&number=1&assignee=1&request_id={REQUEST}");
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(
        stream,
        "POST /inbox/assign HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Cookie: {cookie}\r\nOrigin: http://localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let raw = String::from_utf8_lossy(&raw);
    raw.split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response"))
}

/// The stored choice, its history entry and its event.
fn written(db: &Path) -> (i64, i64, i64) {
    (
        count(
            db,
            "SELECT COUNT(*) FROM inbox_triage WHERE assignee_id = 1",
        ),
        count(
            db,
            "SELECT COUNT(*) FROM inbox_history WHERE action = 'assigned'",
        ),
        count(
            db,
            "SELECT COUNT(*) FROM event WHERE kind = 'inbox.assigned'",
        ),
    )
}

#[test]
fn a_crash_around_an_inbox_write_leaves_all_or_nothing_and_the_retry_applies_once() {
    for point in ["before_commit", "after_commit"] {
        let dir = tempfile::tempdir().expect("a folder");
        let (db, cookie) = prepare(dir.path());

        let mut server = Server::spawn(&db, Some(&format!("{point}:1")));
        server.wait_ready(READY).expect("ready");
        let answer = assign(&server.addr, &cookie);
        assert!(
            answer.is_err(),
            "{point}: the server should have died during the post, it answered {answer:?}"
        );
        assert!(
            server.wait_exit(DIES).is_some(),
            "{point}: the server is still running"
        );
        drop(server);

        let after = written(&db);
        let expected = if point == "before_commit" {
            (0, 0, 0)
        } else {
            (1, 1, 1)
        };
        assert_eq!(after, expected, "{point}: choice, history and event");
        assert_checks_green(&db, &format!("after the crash at {point}"));

        let mut server = Server::spawn(&db, None);
        server.wait_ready(READY).expect("ready again");
        for _ in 0..2 {
            let status = assign(&server.addr, &cookie).expect("answered");
            assert_eq!(status, 303, "{point}: the retry");
        }
        server.kill();
        assert_eq!(written(&db), (1, 1, 1), "{point}: applied once");
        assert_checks_green(&db, &format!("after the retry at {point}"));
    }
}
