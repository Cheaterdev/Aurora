//! The review on a task's Changes tab: the numbered diff with a stable
//! anchor on every line, the review panel with only the buttons the reader
//! may use, decisions sent as plain form posts (once per request id, never
//! onto a newer revision than the page showed), the decision in the task's
//! activity, and the rules that keep it usable at 390px. Needs `git`.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use common::change::{git, repository, seed};

const PASSWORD: &str = "Correct-Horse-Battery-9";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");
const TAB: &str = "/p/AA/1/changes";
const DECIDE: &str = "/p/AA/1/changes/decide";

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        text.push_str(&format!("{k}: {v}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    owner: String,
    stop: Option<oneshot::Sender<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let cookie = resp
            .header("set-cookie")
            .and_then(|v| v.split(';').next())
            .unwrap()
            .to_string();
        let mut server = Server {
            addr,
            store,
            cookie,
            owner: String::new(),
            stop: Some(stop),
            _dir: dir,
        };
        let resp = send(
            addr,
            "POST",
            "/api/v1/keys",
            &[
                ("Cookie", &server.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &json!({"name": "owner key"}).to_string(),
        )
        .await;
        assert_eq!(resp.status, 201, "{}", resp.body);
        server.owner = resp.json()["key"].as_str().unwrap().to_string();
        server
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let auth = format!("Bearer {}", self.owner);
        let resp = send(
            self.addr,
            method,
            path,
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        assert!(
            (200..300).contains(&resp.status),
            "{method} {path}: {} {}",
            resp.status,
            resp.body
        );
        resp.json()
    }

    /// A new person with the role member and a signed-in session's cookie.
    async fn member(&self, name: &str) -> (i64, String) {
        let owned = name.to_string();
        let (id, token) = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [&owned],
                )?;
                let id = tx.last_insert_rowid();
                let session = aurora_store::auth::open_session(tx, aurora_store::now_millis(), id)?;
                Ok((id, session.token))
            })
            .await
            .unwrap();
        let name = self.cookie.split('=').next().unwrap();
        (id, format!("{name}={token}"))
    }

    /// A read-only key of a new member.
    async fn reader(&self) -> String {
        let (id, _) = self.member("Reader").await;
        let made = self
            .ok(
                "POST",
                "/api/v1/keys",
                json!({"name": "reader key", "user_id": id, "scope": "read"}),
            )
            .await;
        made["key"].as_str().unwrap().to_string()
    }

    async fn page(&self, cookie: &str, path: &str) -> String {
        let resp = send(self.addr, "GET", path, &[("Cookie", cookie)], "").await;
        assert_eq!(resp.status, 200, "{path}: {}", resp.body);
        resp.body
    }

    async fn page_by_key(&self, key: &str, path: &str) -> String {
        let auth = format!("Bearer {key}");
        let resp = send(self.addr, "GET", path, &[("Authorization", &auth)], "").await;
        assert_eq!(resp.status, 200, "{path}: {}", resp.body);
        resp.body
    }

    async fn post_form(&self, cookie: &str, path: &str, form: &str) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", cookie),
                ORIGIN,
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            form,
        )
        .await
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }
}

/// Project AA with task 1, whose change has two revisions in a real
/// repository: the first adds `a.txt`, the second rewrites it with hostile
/// text and adds `b.txt`. Answers the server, the repository's folder (kept
/// alive by the returned dir) and the two revisions.
async fn world() -> (Server, tempfile::TempDir, std::path::PathBuf, [String; 2]) {
    let server = Server::start().await;
    server
        .ok(
            "POST",
            "/api/v1/projects",
            json!({"key": "AA", "name": "Alpha"}),
        )
        .await;
    server
        .ok(
            "POST",
            "/api/v1/projects/AA/issue-types",
            json!({"name": "Task"}),
        )
        .await;
    server
        .ok(
            "POST",
            "/api/v1/projects/AA/issues",
            json!({"title": "Review me"}),
        )
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (repo, first) = repository(&dir.path().join("repo"), "run", false);
    let second = commit_on_run(
        &repo,
        &[
            ("a.txt", "a\n<script>alert(1)</script>\nthird\n"),
            ("b.txt", "bee\n"),
        ],
    );
    seed(&server.store, 1, "AA", 1, "builder", &repo, first.clone()).await;
    seed(&server.store, 1, "AA", 1, "builder2", &repo, second.clone()).await;
    (server, dir, repo, [first, second])
}

/// One more commit on the branch `run`, writing `files`.
fn commit_on_run(repo: &std::path::Path, files: &[(&str, &str)]) -> String {
    git(repo, &["checkout", "-q", "run"]);
    for (name, text) in files {
        std::fs::write(repo.join(name), text).unwrap();
    }
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "more"]);
    let head = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "--detach"]);
    head
}

/// The anchor the page gives a file: `f-` and the FNV-1a hash of its path.
fn file_anchor(path: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("f-{hash:016x}")
}

fn field_of(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let at = page
        .find(&marker)
        .unwrap_or_else(|| panic!("no {name} in the page"));
    let rest = &page[at + marker.len()..];
    rest[..rest.find('"').unwrap()].to_string()
}

/// The decision form of `page`, filled with `decision` and `note`.
fn decision(page: &str, decision: &str, note: &str) -> String {
    format!(
        "request_id={}&revision={}&decision={decision}&note={}",
        field_of(page, "request_id"),
        field_of(page, "revision"),
        note.replace('<', "%3C")
            .replace('>', "%3E")
            .replace(' ', "+")
    )
}

fn buttons(page: &str) -> Vec<&'static str> {
    [
        ("value=\"approve\"", "approve"),
        ("value=\"request_changes\"", "request_changes"),
        ("value=\"reject\"", "reject"),
    ]
    .into_iter()
    .filter(|(marker, _)| page.contains(marker))
    .map(|(_, name)| name)
    .collect()
}

#[tokio::test]
async fn the_changes_tab_shows_a_numbered_diff_with_a_stable_anchor_on_every_line() {
    let (s, _dir, _repo, [first, second]) = world().await;
    let tab = s
        .page(&s.cookie, &format!("{TAB}?from={first}&to={second}"))
        .await;
    let a = file_anchor("a.txt");
    let b = file_anchor("b.txt");
    for want in [
        // The file list, each file a block with its anchor, and the steps
        // between files that work without script.
        "class=\"diff-files\"".to_string(),
        format!("href=\"#{a}\""),
        format!("<details class=\"diff-file\" id=\"{a}\" data-path=\"a.txt\" open"),
        format!("<details class=\"diff-file\" id=\"{b}\""),
        format!("href=\"#{b}\" rel=\"next\""),
        format!("href=\"#{a}\" rel=\"prev\""),
        // Lines 2 and 3 of the new a.txt are added, line 1 kept; b.txt's
        // first line is new.
        format!("id=\"{a}-R1\" data-kind=\"context\" data-side=\"new\" data-line=\"1\""),
        format!("id=\"{a}-R2\" data-kind=\"add\" data-side=\"new\" data-line=\"2\""),
        format!("id=\"{b}-R1\" data-kind=\"add\""),
        "<span class=\"diff-num\" data-n=\"1\"></span>".to_string(),
        "&lt;script&gt;alert(1)&lt;/script&gt;".to_string(),
        // The script-only tools start hidden.
        "data-diff=\"collapse\"".to_string(),
    ] {
        assert!(tab.contains(&want), "{want} missing");
    }
    assert!(tab.contains("<div class=\"diff-tools\" data-script-only hidden>"));
    for unwanted in ["<script>alert", " style=\"", "<script>"] {
        assert!(!tab.contains(unwanted), "{unwanted} present");
    }
}

#[tokio::test]
async fn the_review_panel_shows_only_the_buttons_the_reader_may_use() {
    let (s, _dir, _repo, _) = world().await;
    let (mia, mia_cookie) = s.member("Mia").await;
    let reader = s.reader().await;

    // No review yet: the page says which revision and that it has no decision.
    let owner_tab = s.page(&s.cookie, TAB).await;
    assert!(owner_tab.contains("Review of revision 2"), "{owner_tab}");
    assert!(owner_tab.contains("Revision 2 has no decision yet."));
    assert!(owner_tab.contains("not opened"));
    assert_eq!(
        buttons(&owner_tab),
        ["approve", "request_changes", "reject"]
    );
    assert!(owner_tab.contains("<label for=\"review-note\">"));

    // A member not asked to review may only reject; a read-only key nothing.
    let mia_tab = s.page(&mia_cookie, TAB).await;
    assert_eq!(buttons(&mia_tab), ["reject"]);
    let read_tab = s.page_by_key(&reader, TAB).await;
    assert_eq!(buttons(&read_tab), Vec::<&str>::new());
    assert!(!read_tab.contains(DECIDE));
    assert!(read_tab.contains("Only a requested reviewer or the owner"));

    // Asked to review, Mia may approve and request changes too.
    let opened = s
        .ok(
            "POST",
            "/api/v1/projects/AA/issues/1/change/reviews",
            json!({}),
        )
        .await;
    let id = opened["review"]["id"].as_i64().unwrap();
    s.ok(
        "POST",
        &format!("/api/v1/projects/AA/issues/1/change/reviews/{id}/reviewers"),
        json!({"user_id": mia}),
    )
    .await;
    let mia_tab = s.page(&mia_cookie, TAB).await;
    assert_eq!(buttons(&mia_tab), ["approve", "request_changes", "reject"]);
    assert!(mia_tab.contains("no decision yet"), "the reviewer's line");
}

#[tokio::test]
async fn a_person_decides_from_the_page_once_and_the_decision_shows_in_the_activity() {
    let (s, _dir, repo, [_, second]) = world().await;
    let (mia, mia_cookie) = s.member("Mia").await;
    let (_, ned_cookie) = s.member("Ned").await;
    let opened = s
        .ok(
            "POST",
            "/api/v1/projects/AA/issues/1/change/reviews",
            json!({}),
        )
        .await;
    let id = opened["review"]["id"].as_i64().unwrap();
    s.ok(
        "POST",
        &format!("/api/v1/projects/AA/issues/1/change/reviews/{id}/reviewers"),
        json!({"user_id": mia}),
    )
    .await;

    // Ned was not asked: a forged approve is refused with the reason and
    // records nothing.
    let ned_tab = s.page(&ned_cookie, TAB).await;
    let refused = s
        .post_form(&ned_cookie, DECIDE, &decision(&ned_tab, "approve", ""))
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("Not recorded:"), "{}", refused.body);
    assert!(refused.body.contains("role=\"alert\""));
    assert_eq!(s.count("SELECT COUNT(*) FROM review_decision").await, 0);

    // Mia approves with a note; pressing twice records one decision.
    let mia_tab = s.page(&mia_cookie, TAB).await;
    assert_eq!(field_of(&mia_tab, "revision"), second);
    let form = decision(&mia_tab, "approve", "<b>fine</b> by me");
    let first = s.post_form(&mia_cookie, DECIDE, &form).await;
    assert_eq!(first.status, 303, "{}", first.body);
    assert_eq!(
        first.header("location"),
        Some("/p/AA/1/changes#change-review")
    );
    let again = s.post_form(&mia_cookie, DECIDE, &form).await;
    assert_eq!(again.status, 303, "{}", again.body);
    assert_eq!(s.count("SELECT COUNT(*) FROM review_decision").await, 1);

    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("data-state=\"approved\""), "{tab}");
    assert!(tab.contains("&lt;b&gt;fine&lt;/b&gt; by me"));
    assert!(!tab.contains("<b>fine</b>"));
    assert!(!tab.contains("has no decision yet"));
    let task = s.page(&s.cookie, "/p/AA/1").await;
    assert!(
        task.contains("data-kind=\"review.decision_recorded\""),
        "{task}"
    );
    assert!(task.contains("approved the change in review"));

    // A new revision: the page says plainly that it has no decision and
    // that the approval did not carry over; a form drawn for the old one is
    // refused rather than landing on the new one.
    let third = commit_on_run(&repo, &[("c.txt", "see\n")]);
    seed(&s.store, 1, "AA", 1, "builder3", &repo, third).await;
    let stale_form =
        format!("request_id=form-stale-000001&revision={second}&decision=request_changes");
    let stale = s.post_form(&mia_cookie, DECIDE, &stale_form).await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert!(stale.body.contains("a newer revision arrived"));
    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("Review of revision 3"), "{tab}");
    assert!(tab.contains("Revision 3 has no decision yet."));
    assert!(tab.contains("The decisions on revision 2"));
    assert!(tab.contains("do not carry over to it."));

    // The owner rejects; after that nobody gets buttons.
    let rejected = s
        .post_form(&s.cookie, DECIDE, &decision(&tab, "reject", "not this way"))
        .await;
    assert_eq!(rejected.status, 303, "{}", rejected.body);
    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("data-state=\"rejected\""));
    assert_eq!(buttons(&tab), Vec::<&str>::new());
    assert!(tab.contains("This revision was rejected."));
    let task = s.page(&mia_cookie, "/p/AA/1").await;
    assert!(task.contains("rejected the change in review"));
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'review.decision_recorded'")
            .await,
        2
    );
}

#[tokio::test]
async fn the_owner_overrides_the_review_gate_from_the_page_with_a_confirm_step() {
    const OVERRIDE: &str = "/p/AA/1/changes/override";
    let (s, _dir, _repo, [first, second]) = world().await;
    let (_, mia_cookie) = s.member("Mia").await;

    // Nothing to override while integration is off.
    assert!(!s.page(&s.cookie, TAB).await.contains(OVERRIDE));
    s.ok(
        "PUT",
        "/api/v1/projects/AA/integration",
        json!({"allowed": true}),
    )
    .await;

    // Only the owner gets the control, folded so that confirming is a second
    // step; a forged press by anyone else is refused.
    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("<details class=\"change-override\">"), "{tab}");
    assert!(tab.contains("Confirm: allow without approval"));
    assert!(tab.contains("Reason (optional)"));
    assert!(!s.page(&mia_cookie, TAB).await.contains(OVERRIDE));
    let form = |revision: &str, id: &str| format!("request_id={id}&revision={revision}&reason=");
    let forged = s
        .post_form(&mia_cookie, OVERRIDE, &form(&second, "form-over-000001"))
        .await;
    assert_eq!(forged.status, 403, "{}", forged.body);
    assert!(forged.body.contains("Not overridden:"));
    let stale = s
        .post_form(&s.cookie, OVERRIDE, &form(&first, "form-over-000002"))
        .await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(s.count("SELECT COUNT(*) FROM review_override").await, 0);

    let press = form(&second, "form-over-000003");
    for _ in 0..2 {
        let done = s.post_form(&s.cookie, OVERRIDE, &press).await;
        assert_eq!(done.status, 303, "{}", done.body);
    }
    assert_eq!(s.count("SELECT COUNT(*) FROM review_override").await, 1);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM review_override WHERE reason = 'No reason given.'")
            .await,
        1
    );
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'gate.overridden'")
            .await,
        1
    );
    let tab = s.page(&s.cookie, TAB).await;
    assert!(!tab.contains(OVERRIDE));
    assert!(tab.contains("to be integrated without an approval"));
}

#[tokio::test]
async fn a_reader_without_an_approve_button_is_told_why_and_who_can() {
    let (s, _dir, _repo, _) = world().await;
    let (mia, mia_cookie) = s.member("Mia").await;
    let tab = s.page(&mia_cookie, TAB).await;
    assert!(
        tab.contains(
            "you are not a requested reviewer of this revision. Who can approve: the owner."
        ),
        "{tab}"
    );

    // The owner keeps the Approve button on a run they started.
    s.store
        .write(|tx| Ok(tx.execute("UPDATE run SET created_by = 1", [])?))
        .await
        .unwrap();
    let tab = s.page(&s.cookie, TAB).await;
    assert!(buttons(&tab).contains(&"approve"), "{tab}");

    s.store
        .write(move |tx| Ok(tx.execute("UPDATE run SET created_by = ?1", [mia])?))
        .await
        .unwrap();
    let tab = s.page(&mia_cookie, TAB).await;
    assert!(
        tab.contains("you started the run that made this revision. Who can approve: the owner."),
        "{tab}"
    );

    let opened = s
        .ok(
            "POST",
            "/api/v1/projects/AA/issues/1/change/reviews",
            json!({}),
        )
        .await;
    let id = opened["review"]["id"].as_i64().unwrap();
    s.ok(
        "POST",
        &format!("/api/v1/projects/AA/issues/1/change/reviews/{id}/reviewers"),
        json!({"user_id": mia}),
    )
    .await;
    s.store
        .write(|tx| Ok(tx.execute("UPDATE run SET created_by = 1", [])?))
        .await
        .unwrap();
    let (_, ned_cookie) = s.member("Ned").await;
    let tab = s.page(&ned_cookie, TAB).await;
    assert!(tab.contains("Who can approve: Mia, the owner."), "{tab}");
    assert!(
        !s.page(&mia_cookie, TAB)
            .await
            .contains("You cannot approve")
    );
}

#[tokio::test]
async fn the_card_page_shows_validation_and_the_owner_overrides_its_gate_from_the_page() {
    let (s, _dir, _repo, [_, second]) = world().await;
    let page = s.page(&s.cookie, "/p/AA/1").await;
    assert!(page.contains("data-state=\"not_required\""), "{page}");
    s.ok(
        "POST",
        "/api/v1/projects/AA/test-definitions",
        json!({"name": "unit", "command": ["cargo", "test"]}),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/AA/workflows",
        json!({"definition": {"name": "tests", "links": [
            {"key": "r", "on": "issue.completed",
             "action": {"kind": "require_tests", "definitions": ["unit"]}},
        ]}}),
    )
    .await;
    s.ok(
        "POST",
        "/api/v1/projects/AA/workflows/tests/enable",
        Value::Null,
    )
    .await;
    let page = s.page(&s.cookie, "/p/AA/1").await;
    assert!(page.contains("data-state=\"pending\""), "{page}");
    assert!(page.contains(&second[..10]), "the revision tested");
    let task = s
        .ok("GET", "/api/v1/projects/AA/issues/1", Value::Null)
        .await;
    assert_eq!(task["validation"]["state"], "pending", "{task}");
    assert_eq!(task["validation"]["revision"], second.as_str());

    for path in ["integration", "validation-requirement"] {
        let key = if path == "integration" {
            "allowed"
        } else {
            "required"
        };
        s.ok(
            "PUT",
            &format!("/api/v1/projects/AA/{path}"),
            json!({ key: true }),
        )
        .await;
    }
    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("Confirm: allow without validation"), "{tab}");
    let form = format!("request_id=form-valid-000001&revision={second}&reason=&gate=validation");
    let done = s
        .post_form(&s.cookie, "/p/AA/1/changes/override", &form)
        .await;
    assert_eq!(done.status, 303, "{}", done.body);
    assert_eq!(s.count("SELECT COUNT(*) FROM validation_override").await, 1);
    let tab = s.page(&s.cookie, TAB).await;
    assert!(tab.contains("without passed validation"), "{tab}");
}

#[tokio::test]
async fn the_task_page_points_to_the_changes_tab_when_integration_is_allowed() {
    let (s, _dir, _repo, _) = world().await;
    let off = s.page(&s.cookie, "/p/AA/1").await;
    assert!(off.contains("Aurora does not merge it."), "{off}");
    s.ok(
        "PUT",
        "/api/v1/projects/AA/integration",
        json!({"allowed": true}),
    )
    .await;
    let on = s.page(&s.cookie, "/p/AA/1").await;
    assert!(!on.contains("Aurora does not merge it."), "{on}");
    assert!(!on.contains("git merge --no-ff"));
    assert!(on.contains("<a href=\"/p/AA/1/changes\">Changes tab</a>"));
}

#[tokio::test]
async fn the_run_page_points_to_the_changes_tab_except_for_a_run_on_a_worker() {
    let (s, _dir, _repo, _) = world().await;
    let off = s.page(&s.cookie, "/p/AA/runs/2").await;
    assert!(off.contains("Aurora does not merge it."), "{off}");
    s.ok(
        "PUT",
        "/api/v1/projects/AA/integration",
        json!({"allowed": true}),
    )
    .await;
    for path in ["/p/AA/runs/2", "/p/AA/runs/2/live"] {
        let on = s.page(&s.cookie, path).await;
        assert!(!on.contains("Aurora does not merge it."), "{on}");
        assert!(!on.contains("git merge --no-ff"));
        assert!(on.contains("<a href=\"/p/AA/1/changes\">Changes tab</a>"));
    }

    // Its commits may be on that computer only.
    s.reader().await;
    s.store
        .write(|tx| {
            tx.execute(
                "INSERT INTO workers (name, user_id, key_id, created)
                 SELECT 'laptop', user_id, id, 0 FROM api_key WHERE name = 'reader key'",
                [],
            )?;
            Ok(tx.execute(
                "UPDATE run SET worker_id = last_insert_rowid() WHERE id = 2",
                [],
            )?)
        })
        .await
        .unwrap();
    let worker = s.page(&s.cookie, "/p/AA/runs/2").await;
    assert!(worker.contains("ran on the worker"), "{worker}");
    assert!(worker.contains("git merge --no-ff"));
    assert!(!worker.contains("<a href=\"/p/AA/1/changes\">Changes tab</a>"));
}

fn stylesheet() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/app.css"))
        .unwrap()
        .replace("\r\n", "\n")
}

fn rule(css: &str, marker: &str) -> String {
    let at = css.find(marker).unwrap_or_else(|| panic!("{marker}"));
    css[at..at + css[at..].find('}').expect("closes")].to_string()
}

/// At 390px the diff scrolls inside its box, the file list sits above the
/// diff and the panel and its buttons stack; on a wide screen the file list
/// stays beside the diff.
#[test]
fn the_review_surface_fits_a_phone_and_uses_the_room_of_a_wide_screen() {
    let css = stylesheet();
    let scroll = rule(&css, "\n.diff-scroll {");
    assert!(scroll.contains("overflow-x: auto") && scroll.contains("max-width: 100%"));
    // One column unless the screen is wide; only there is the list sticky.
    assert!(rule(&css, "\n.diff-layout {").contains("grid-template-columns: minmax(0, 1fr)"));
    assert!(!rule(&css, "\n.diff-files {").contains("sticky"));
    let wide = css
        .find("@media (min-width: 1000px) {\n  .diff-layout {")
        .expect("the wide rule");
    let wide = &css[wide..wide + css[wide..].find("\n}\n").unwrap()];
    assert!(wide.contains("position: sticky"), "{wide}");
    for narrow in ["\n.diff-body {", "\n.review-grid > * {"] {
        assert!(rule(&css, narrow).contains("min-width: 0"), "{narrow}");
    }
    assert!(rule(&css, "\n.review-grid {").contains("minmax(min(100%, 18rem), 1fr)"));
    let phone = css
        .find("@media (max-width: 480px) {\n  .review-actions {")
        .expect("the phone rule");
    assert!(css[phone..phone + 120].contains("flex-direction: column"));
    // Line numbers are not part of the copied text.
    assert!(rule(&css, "\n.diff-num::before {").contains("content: attr(data-n)"));
    assert!(rule(&css, "\n.diff-num {").contains("user-select: none"));
}

/// The line anchors of a page, sorted.
fn line_ids(page: &str) -> Vec<&str> {
    let mut ids: Vec<&str> = page
        .split(" id=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|id| id.starts_with("f-") && (id.contains("-L") || id.contains("-R")))
        .collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn the_side_by_side_layout_shows_the_same_lines_and_threads_and_is_remembered() {
    let (s, _dir, _repo, [first, second]) = world().await;
    let shown = format!("{TAB}?from={first}&to={second}");
    s.ok(
        "POST",
        "/api/v1/projects/AA/issues/1/change/reviews",
        json!({}),
    )
    .await;
    let line = format!("{}-R2", file_anchor("a.txt"));
    let boxed = s
        .page(&s.cookie, &format!("{shown}&path=a.txt&side=new&line=2"))
        .await;
    let form = format!(
        "request_id={}&revision={second}&path=a.txt&side=new&line=2&body={}",
        field_after(&boxed, &format!("id=\"{line}\""), "request_id"),
        plain("Side by side too")
    );
    let posted = s
        .post_form(&s.cookie, "/p/AA/1/changes/comments", &form)
        .await;
    assert_eq!(posted.status, 303, "{}", posted.body);
    let thread: i64 = s
        .count("SELECT MAX(id) FROM comment WHERE anchor_line = 2")
        .await;

    // Unified by default, with a plain link to each layout.
    let unified = s.page(&s.cookie, &shown).await;
    assert!(unified.contains("data-layout=\"unified\""));
    assert!(!unified.contains("diff-split"));
    let to_split = format!(
        "href=\"/p/AA/1/changes?from={first}&amp;to={second}&amp;layout=split#change-diff\""
    );
    assert!(unified.contains(&to_split), "{unified}");

    // Following the link shows the split layout and remembers it.
    let resp = send(
        s.addr,
        "GET",
        &format!("{shown}&layout=split"),
        &[("Cookie", &s.cookie)],
        "",
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let remembered = resp.header("set-cookie").expect("the layout cookie");
    assert!(
        remembered.starts_with("aurora_diff_layout=split;"),
        "{remembered}"
    );
    let split = resp.body;
    assert!(split.contains("data-layout=\"split\""));
    assert!(split.contains("class=\"diff-scroll diff-split\""));
    assert!(split.contains("class=\"meta diff-narrow-note\""));
    // The same anchored lines, and the thread under its line.
    assert_eq!(line_ids(&split), line_ids(&unified));
    assert!(!line_ids(&split).is_empty());
    let under = &split[split.find(&format!("id=\"{line}\"")).unwrap()..];
    assert!(
        under.find(&format!("id=\"rt-{thread}\"")).unwrap() < under.find("rel=\"next\"").unwrap()
    );
    assert!(split.contains("Side by side too"));

    // The cookie alone brings it back; choosing unified sets it back.
    let with_cookie = format!("{}; aurora_diff_layout=split", s.cookie);
    let again = s.page(&with_cookie, &shown).await;
    assert!(again.contains("class=\"diff-scroll diff-split\""));
    let resp = send(
        s.addr,
        "GET",
        &format!("{shown}&layout=unified"),
        &[("Cookie", &with_cookie)],
        "",
    )
    .await;
    assert!(!resp.body.contains("diff-split\""));
    assert!(
        resp.header("set-cookie")
            .is_some_and(|c| c.starts_with("aurora_diff_layout=unified;"))
    );
    let junk = format!("{}; aurora_diff_layout=%3Cx%3E", s.cookie);
    assert!(
        s.page(&junk, &shown)
            .await
            .contains("data-layout=\"unified\"")
    );
}

/// Two columns only when there is room: under 700px each run's columns stack
/// and the old copy of unchanged lines is hidden, which reads as unified.
#[test]
fn the_side_by_side_layout_falls_back_to_unified_on_a_narrow_screen() {
    let css = stylesheet();
    assert!(rule(&css, "\n.diff-split-run {").contains("minmax(0, 1fr) minmax(0, 1fr)"));
    assert!(rule(&css, "\n.diff-narrow-note {").contains("display: none"));
    let narrow = css
        .find("@media (max-width: 699px) {\n  .diff-narrow-note {")
        .expect("the narrow rule");
    let narrow = &css[narrow..narrow + css[narrow..].find("\n}\n").unwrap()];
    assert!(
        narrow.contains("grid-template-columns: minmax(0, 1fr);"),
        "{narrow}"
    );
    assert!(
        narrow.contains("[data-side=\"old\"] [data-kind=\"context\"]"),
        "{narrow}"
    );
}

/// The value of `name` in the first form of `page` after `from`.
fn field_after(page: &str, from: &str, name: &str) -> String {
    let at = page
        .find(from)
        .unwrap_or_else(|| panic!("no {from} in the page"));
    field_of(&page[at..], name)
}

fn plain(text: &str) -> String {
    text.replace(' ', "+")
}

#[tokio::test]
async fn a_reviewer_comments_on_a_line_replies_and_resolves_from_the_page() {
    let (s, _dir, _repo, [first, second]) = world().await;
    let shown = format!("{TAB}?from={first}&to={second}");
    let (mia, mia_cookie) = s.member("Mia").await;
    let (_, ned_cookie) = s.member("Ned").await;
    let opened = s
        .ok(
            "POST",
            "/api/v1/projects/AA/issues/1/change/reviews",
            json!({}),
        )
        .await;
    let id = opened["review"]["id"].as_i64().unwrap();
    s.ok(
        "POST",
        &format!("/api/v1/projects/AA/issues/1/change/reviews/{id}/reviewers"),
        json!({"user_id": mia}),
    )
    .await;

    // A general comment from the plain form, drawn below the diff; Mia, a
    // requested reviewer, finds it in her inbox with a link to the tab.
    let tab = s.page(&s.cookie, &shown).await;
    assert!(tab.contains("id=\"change-comments\""), "{tab}");
    assert!(tab.contains("0 open comment thread(s)"));
    let general = format!(
        "request_id={}&revision={second}&body={}",
        field_after(&tab, "id=\"change-comments\"", "request_id"),
        plain("Looks close overall")
    );
    let posted = s
        .post_form(&s.cookie, "/p/AA/1/changes/comments", &general)
        .await;
    assert_eq!(posted.status, 303, "{}", posted.body);
    assert_eq!(
        posted.header("location"),
        Some("/p/AA/1/changes#change-comments")
    );
    let again = s
        .post_form(&s.cookie, "/p/AA/1/changes/comments", &general)
        .await;
    assert_eq!(again.status, 303);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM comment WHERE review_id IS NOT NULL")
            .await,
        1
    );
    let tab = s.page(&s.cookie, &shown).await;
    let said = tab.find("Looks close overall").unwrap();
    assert!(said > tab.find("class=\"diff-layout\"").unwrap());
    let inbox = s.page(&mia_cookie, "/notifications").await;
    assert!(
        inbox.contains("href=\"/p/AA/1/changes#change-comments\""),
        "{inbox}"
    );
    assert!(inbox.contains("Review of AA-1"));

    // Mia chooses line 2 of a.txt: its number is a plain link that opens
    // the line's comment box under the line.
    let line = format!("{}-R2", file_anchor("a.txt"));
    let mia_tab = s.page(&mia_cookie, &shown).await;
    let link = format!(
        "/p/AA/1/changes?from={first}&amp;to={second}&amp;path=a.txt&amp;side=new&amp;line=2#{line}"
    );
    assert!(mia_tab.contains(&link), "{mia_tab}");
    let boxed = s
        .page(&mia_cookie, &format!("{shown}&path=a.txt&side=new&line=2"))
        .await;
    let under = &boxed[boxed.find(&format!("id=\"{line}\"")).unwrap()..];
    assert!(under.contains("Comment on this line"));
    let form = format!(
        "request_id={}&revision={second}&path=a.txt&side=new&line=2&body={}",
        field_after(&boxed, &format!("id=\"{line}\""), "request_id"),
        plain("Escape this %3Cscript%3E")
    );
    let posted = s
        .post_form(&mia_cookie, "/p/AA/1/changes/comments", &form)
        .await;
    assert_eq!(posted.status, 303, "{}", posted.body);
    assert_eq!(
        posted.header("location"),
        Some(format!("/p/AA/1/changes#{line}").as_str())
    );
    let thread: i64 = s
        .count("SELECT MAX(id) FROM comment WHERE anchor_line = 2")
        .await;

    // The thread shows under its line, open, and counts in the panel.
    let tab = s.page(&s.cookie, &shown).await;
    let under = &tab[tab.find(&format!("id=\"{line}\"")).unwrap()..];
    let drawn = under.find(&format!("id=\"rt-{thread}\"")).unwrap();
    assert!(drawn < under.find("rel=\"next\"").unwrap());
    assert!(tab.contains("Escape this &lt;script&gt;"));
    assert!(tab.contains("2 open comment thread(s)"));

    // The owner replies from the thread's reply form.
    assert!(tab.contains(&format!("name=\"parent\" value=\"{thread}\"")));
    let reply = format!(
        "request_id=form-reply-000001&revision={second}&parent={thread}&body={}",
        plain("Done in the next revision")
    );
    let posted = s
        .post_form(&s.cookie, "/p/AA/1/changes/comments", &reply)
        .await;
    assert_eq!(posted.status, 303, "{}", posted.body);
    assert_eq!(
        posted.header("location"),
        Some(format!("/p/AA/1/changes#rt-{thread}").as_str())
    );

    // Ned was not asked and did not write it: no Resolve button for him,
    // and a forged one is refused.
    let ned_tab = s.page(&ned_cookie, &shown).await;
    let ned_thread = &ned_tab[ned_tab.find(&format!("id=\"rt-{thread}\"")).unwrap()..];
    let ned_thread = &ned_thread[..ned_thread.find("</details>").unwrap()];
    assert!(!ned_thread.contains("value=\"resolve\""), "{ned_thread}");
    let action = format!("/p/AA/1/changes/comments/{thread}");
    let forged = s
        .post_form(
            &ned_cookie,
            &action,
            &format!("request_id=form-ned-000001&review={id}&action=resolve"),
        )
        .await;
    assert_eq!(forged.status, 403, "{}", forged.body);
    assert!(forged.body.contains("Not saved:"));

    // Mia edits her comment and resolves the thread; it is drawn collapsed.
    let edited = s
        .post_form(
            &mia_cookie,
            &action,
            &format!(
                "request_id=form-edit-000001&review={id}&action=edit&body={}",
                plain("Escape this text")
            ),
        )
        .await;
    assert_eq!(edited.status, 303, "{}", edited.body);
    let resolved = s
        .post_form(
            &mia_cookie,
            &action,
            &format!("request_id=form-res-000001&review={id}&action=resolve"),
        )
        .await;
    assert_eq!(resolved.status, 303, "{}", resolved.body);
    assert_eq!(
        resolved.header("location"),
        Some(format!("/p/AA/1/changes#rc-{thread}").as_str())
    );
    let tab = s.page(&s.cookie, &shown).await;
    let block = format!("id=\"rt-{thread}\" data-state=\"resolved\">");
    assert!(tab.contains(&block), "{tab}");
    assert!(tab.contains("Escape this text"));
    assert!(tab.contains("Done in the next revision"));
    assert!(tab.contains("1 open comment thread(s)"));
    assert!(tab.contains("value=\"reopen\""));

    // A read-only key sees the threads but no forms to write.
    let reader = s.reader().await;
    let read = s.page_by_key(&reader, &shown).await;
    assert!(read.contains("Looks close overall"));
    assert!(!read.contains("/changes/comments"));
}

#[tokio::test]
async fn a_new_revision_carries_unchanged_lines_marks_changed_ones_outdated_and_links_since_the_review()
 {
    // The fixture's runs record no base, so the page is asked for a pair.
    let (s, _dir, repo, [first, second]) = world().await;
    let (mia, mia_cookie) = s.member("Mia").await;
    let reviews = "/api/v1/projects/AA/issues/1/change/reviews";
    let opened = s.ok("POST", reviews, json!({})).await;
    let id = opened["review"]["id"].as_i64().unwrap();
    s.ok(
        "POST",
        &format!("{reviews}/{id}/reviewers"),
        json!({"user_id": mia}),
    )
    .await;
    let comments = format!("{reviews}/{id}/comments");
    let on =
        |line: i64, body: &str| json!({"body": body, "path": "a.txt", "side": "new", "line": line});
    let kept =
        s.ok("POST", &comments, on(3, "Keep this third line")).await["thread"]["comment"]["id"]
            .as_i64()
            .unwrap();
    let changed =
        s.ok("POST", &comments, on(2, "Escape the script")).await["thread"]["comment"]["id"]
            .as_i64()
            .unwrap();
    let mia_tab = s.page(&mia_cookie, TAB).await;
    let approved = s
        .post_form(&mia_cookie, DECIDE, &decision(&mia_tab, "approve", ""))
        .await;
    assert_eq!(approved.status, 303, "{}", approved.body);

    // Revision 3 adds a line on top and rewrites line 2: "third" moves to
    // line 4 and its thread follows; the rewritten line's thread is outdated.
    let third = commit_on_run(&repo, &[("a.txt", "top\na\nrewritten\nthird\n")]);
    seed(&s.store, 1, "AA", 1, "builder3", &repo, third.clone()).await;
    let latest = format!("{TAB}?from={first}&to={third}");
    let tab = s.page(&mia_cookie, &latest).await;
    let moved = format!("id=\"{}-R4\"", file_anchor("a.txt"));
    let under = &tab[tab.find(&moved).unwrap()..];
    let drawn = under.find(&format!("id=\"rt-{kept}\"")).unwrap();
    assert!(drawn < under.find("rel=\"next\"").unwrap_or(under.len()));
    assert!(tab.contains("carried over from revision 2"), "{tab}");
    let block = &tab[tab.find(&format!("id=\"rt-{changed}\"")).unwrap()..];
    let block = &block[..block.find("</details>").unwrap()];
    assert!(block.contains("outdated"), "{block}");
    assert!(block.contains("The line changed in a later revision."));
    assert!(block.contains(&format!("?to={second}#{}-R2", file_anchor("a.txt"))));
    assert!(!block.contains("name=\"parent\""));
    assert!(tab.contains("2 open comment thread(s)"));

    // Mia decided on revision 2: the page offers the diff since then and
    // says she must review again.
    let since = format!("/p/AA/1/changes?from={second}&amp;to={third}#change-diff");
    assert!(tab.contains(&since), "{tab}");
    assert!(tab.contains("Changes since your last review (revision 2)"));
    assert!(tab.contains("To review again: Mia."));
    let shown = s
        .page(&mia_cookie, &format!("{TAB}?from={second}&to={third}"))
        .await;
    assert!(shown.contains("Showing the changes since your last review (revision 2)."));

    // A resolved thread stays resolved and is not carried.
    let resolved = s
        .post_form(
            &s.cookie,
            &format!("/p/AA/1/changes/comments/{kept}"),
            &format!("request_id=form-res-000002&review={id}&action=resolve"),
        )
        .await;
    assert_eq!(resolved.status, 303, "{}", resolved.body);
    let tab = s.page(&mia_cookie, &latest).await;
    assert!(!tab.contains(&format!("id=\"rt-{kept}\"")));
    assert!(tab.contains("1 open comment thread(s)"));
}
