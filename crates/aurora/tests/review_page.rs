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

mod common;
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
