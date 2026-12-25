//! The validation pages: definitions and rules through the forms, the effective
//! policy, running and reading results, and who may do what. Needs `git` on
//! `PATH`.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use aurora_store::Store;
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::issues::{self, NewIssue};
use aurora_store::{now_millis, projects};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::change;

const PAGE: &str = "/p/TRK/validation";
const DEFINITIONS: &str = "/p/TRK/validation/definitions";
const RULES: &str = "/p/TRK/validation/rules";
const RUN: &str = "/p/TRK/validation/run";
const RESULTS: &str = "/p/TRK/validation/runs";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");

struct Resp {
    status: u16,
    head: String,
    body: String,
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
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap();
    Resp {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

struct World {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    dir: tempfile::TempDir,
}

impl Drop for World {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
}

impl World {
    /// A server with project TRK and its task 1.
    async fn start() -> World {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            std::future::pending(),
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            "name=owner&password=Correct-Horse-Battery-9",
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let cookie = resp
            .head
            .lines()
            .find_map(|l| l.strip_prefix("set-cookie: "))
            .and_then(|v| v.split(';').next())
            .unwrap()
            .to_string();
        store
            .write(|tx| {
                let owner = Principal {
                    user_id: 1,
                    role: Role::Owner,
                    scope: Scope::Write,
                };
                projects::create_project(tx, 1, &owner, "TRK", "Tracker", None)?;
                projects::create_issue_type(tx, 1, &owner, "TRK", "Task")?;
                let issue = NewIssue {
                    title: "work".into(),
                    ..NewIssue::default()
                };
                issues::create_issue(tx, 1, &owner, "TRK", issue)?;
                Ok(())
            })
            .await
            .unwrap();
        World {
            addr,
            store,
            cookie,
            dir,
        }
    }

    /// The session cookie of a new member.
    async fn member(&self) -> String {
        let token = self
            .store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                    [],
                )?;
                Ok(auth::open_session(tx, now_millis(), 7)?.token)
            })
            .await
            .unwrap();
        let name = self.cookie.split('=').next().unwrap();
        format!("{name}={token}")
    }

    async fn get_as(&self, cookie: &str, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", cookie)], "").await
    }

    async fn get(&self, path: &str) -> String {
        let resp = self.get_as(&self.cookie, path).await;
        assert_eq!(resp.status, 200, "{path}: {}", resp.body);
        assert!(!resp.body.contains("style="), "{path}");
        assert!(!resp.body.contains("<script>"), "{path}");
        resp.body
    }

    async fn post_as(
        &self,
        cookie: &str,
        origin: (&str, &str),
        path: &str,
        fields: &[(&str, &str)],
    ) -> Resp {
        let body: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
            .collect();
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", cookie),
                origin,
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &body.join("&"),
        )
        .await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        self.post_as(&self.cookie, ORIGIN, path, fields).await
    }

    async fn done(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let resp = self.post(path, fields).await;
        assert_eq!(resp.status, 303, "{path}: {}", resp.body);
        resp
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }
}

fn definition<'a>(name: &'a str, command: &'a str, id: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("form", "definition-new"),
        ("name", name),
        ("command", command),
        ("env", "A=1\r\nB=x=y"),
        ("timeout", "60"),
        ("cost", "cheap"),
        ("request_id", id),
    ]
}

const RULE: &str = r#"{"trigger":"task_completion","mode":"add","definitions":["version"]}"#;

#[tokio::test]
async fn definitions_and_rules_are_managed_through_the_forms() {
    let world = World::start().await;
    let empty = world.get(PAGE).await;
    assert!(empty.contains("No tests yet"));
    assert!(empty.contains("href=\"/p/TRK/validation\""));
    assert!(empty.contains("name=\"viewport\""));

    let made = definition("version", "git\r\n--version\r\n", "form-definition-1");
    world.done(DEFINITIONS, &made).await;
    world.done(DEFINITIONS, &made).await;
    assert_eq!(
        world.count("SELECT COUNT(*) FROM test_definition").await,
        1,
        "the same form twice adds once"
    );
    assert!(world.get(PAGE).await.contains("git --version"));

    let refused = world
        .post(
            DEFINITIONS,
            &definition("<b>typed</b>", "", "form-definition-2"),
        )
        .await;
    assert!((400..500).contains(&refused.status), "{}", refused.status);
    assert!(
        refused.body.contains(
            "id=\"definition-new\" aria-labelledby=\"definition-new-title\" \
             aria-describedby=\"definition-new-about\" data-open-on-load"
        ),
        "the refused form comes back open"
    );
    assert_eq!(refused.body.matches("data-open-on-load").count(), 1);
    assert!(refused.body.contains("role=\"alert\""));
    assert!(refused.body.contains("&lt;b&gt;typed&lt;/b&gt;"));
    assert!(!refused.body.contains("<b>typed"));

    let save = format!("{DEFINITIONS}/1/save");
    for (path, id) in [(DEFINITIONS, "form-line-1"), (save.as_str(), "form-line-2")] {
        let refused = world
            .post(path, &definition("unit", "cargo test --workspace", id))
            .await;
        assert_eq!(refused.status, 422, "{}", refused.body);
        assert!(refused.body.contains("put each argument on its own line"));
    }
    assert_eq!(world.count("SELECT COUNT(*) FROM test_definition").await, 1);
    let quoted = definition("spaced", "\"/opt/my tools/run\"\r\n--all", "form-quoted-1");
    world.done(DEFINITIONS, &quoted).await;
    assert_eq!(
        world
            .count(
                "SELECT COUNT(*) FROM test_definition \
                 WHERE command = '[\"/opt/my tools/run\",\"--all\"]'"
            )
            .await,
        1
    );
    let shown = world.get(PAGE).await;
    assert!(shown.contains("&quot;/opt/my tools/run&quot;\n--all"));
    world.done(&format!("{DEFINITIONS}/2/remove"), &[]).await;

    let none = world
        .post(
            RULES,
            &[
                ("form", "project-new"),
                ("trigger", "task_completion"),
                ("action", "save"),
                ("request_id", "form-rule-0"),
            ],
        )
        .await;
    assert!(
        none.body.contains("choose at least one test"),
        "{}",
        none.body
    );

    world
        .done(
            &save,
            &definition("version", "git\r\nversion", "form-save-1"),
        )
        .await;
    assert!(world.get(PAGE).await.contains("git version"));

    let add = [
        ("form", "project-new"),
        ("trigger", "task_completion"),
        ("mode", "add"),
        ("definition", "version"),
        ("action", "save"),
        ("request_id", "form-rule-1"),
    ];
    world.done(RULES, &add).await;
    let shown = world.get(&format!("{PAGE}?task=TRK-1")).await;
    assert!(shown.contains("Task completion: version"));
    assert!(shown.contains("from the project"));
    assert!(shown.contains("Rules of this task"));
    assert!(
        shown.contains("id=\"tab-rules\" aria-controls=\"panel-rules\" aria-selected=\"true\"")
    );
    // The one field of "Check a task" takes a task or an area.
    let checked = world.get(&format!("{PAGE}?check=trk-1")).await;
    assert!(checked.contains("Rules of this task"));
    let checked = world.get(&format!("{PAGE}?check=src-1")).await;
    assert!(checked.contains("Work in") && !checked.contains("Rules of this task"));
    assert!(
        world
            .get(&format!("{PAGE}?task=99"))
            .await
            .contains("There is no task 99.")
    );

    let used = world.post(&format!("{DEFINITIONS}/1/remove"), &[]).await;
    assert_eq!(used.status, 409, "{}", used.body);

    let stale = world
        .post(
            RULES,
            &[
                ("form", "project-0"),
                ("index", "0"),
                ("expected", "{}"),
                ("trigger", "task_completion"),
                ("action", "save"),
                ("request_id", "form-rule-2"),
            ],
        )
        .await;
    assert!((400..500).contains(&stale.status), "{}", stale.status);
    assert!(stale.body.contains("changed since this page was loaded"));
    // The dialog shows the rule as it is now, not what was typed for the old one.
    assert!(
        stale
            .body
            .contains("name=\"definition\" value=\"version\" checked")
    );

    // An area that switches the check off, and a rule of the task itself.
    world
        .done(
            RULES,
            &[
                ("area", "docs"),
                ("trigger", "task_completion"),
                ("mode", "replace"),
                ("action", "save"),
                ("request_id", "form-rule-3"),
            ],
        )
        .await;
    let docs = world.get(&format!("{PAGE}?area=docs")).await;
    assert!(docs.contains("Work in"));
    assert!(docs.contains("Task completion: nothing only"));
    let of_task = world
        .done(
            RULES,
            &[
                ("task", "1"),
                ("trigger", "manual"),
                ("definition", "version"),
                ("action", "save"),
                ("request_id", "form-rule-4"),
            ],
        )
        .await;
    assert!(
        of_task.head.contains("/p/TRK/validation?done=saved&task=1"),
        "{}",
        of_task.head
    );
    assert!(
        world
            .get(&format!("{PAGE}?task=1"))
            .await
            .contains("from this task")
    );

    for (id, fields) in [
        ("form-rule-5", vec![("index", "0"), ("expected", RULE)]),
        (
            "form-rule-6",
            vec![
                ("area", "docs"),
                ("index", "0"),
                (
                    "expected",
                    r#"{"trigger":"task_completion","mode":"replace","definitions":[]}"#,
                ),
            ],
        ),
        (
            "form-rule-7",
            vec![
                ("task", "1"),
                ("index", "0"),
                (
                    "expected",
                    r#"{"trigger":"manual","mode":"add","definitions":["version"]}"#,
                ),
            ],
        ),
    ] {
        let mut fields = fields;
        fields.push(("action", "remove"));
        fields.push(("request_id", id));
        world.done(RULES, &fields).await;
    }
    assert_eq!(
        world.count("SELECT COUNT(*) FROM validation_policy").await,
        0
    );
    world.done(&format!("{DEFINITIONS}/1/remove"), &[]).await;
    assert!(world.get(PAGE).await.contains("No tests yet"));
}

#[tokio::test]
async fn a_run_is_started_and_read_on_the_results_page() {
    let world = World::start().await;
    assert!(world.get(RESULTS).await.contains("Nothing has run yet"));
    world
        .done(
            DEFINITIONS,
            &definition("version", "git\r\n--version", "form-definition-1"),
        )
        .await;
    let (repo, work) =
        change::repository(&world.dir.path().join("repo"), "aurora/TRK-1-run1", false);

    let run = [("number", "TRK-1"), ("definition", "1")];
    let early = world.post(RUN, &run).await;
    assert!((400..500).contains(&early.status), "{}", early.status);
    assert!(early.body.contains("href=\"/p/TRK/settings/repository\""));

    change::seed(&world.store, 1, "TRK", 1, "bot", &repo, work.clone()).await;
    let queued = world.done(RUN, &run).await;
    assert!(queued.head.contains("done=queued"), "{}", queued.head);

    let started = Instant::now();
    let list = loop {
        let body = world.get(RESULTS).await;
        if body.contains("data-state=\"passed\"") {
            break body;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{body}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(list.contains(&work[..12]));
    assert!(list.contains("aria-controls=\"panel-results\" aria-selected=\"true\""));
    assert!(list.contains("<strong>1 of 1</strong>"), "{list}");
    assert!(list.contains("Last results: 1 passed, 0 failed, 0 inconclusive"));
    let one = world.get(&format!("{RESULTS}/1")).await;
    assert!(one.contains("git version"), "{one}");
    assert!(one.contains("Run again"));

    world
        .done(RUN, &[("definition", "1"), ("revision_id", "1")])
        .await;
    assert_eq!(world.count("SELECT COUNT(*) FROM validation_run").await, 2);
    let nothing = world
        .done(RUN, &[("number", "1"), ("definition", "manual")])
        .await;
    assert!(nothing.head.contains("done=nothing"), "{}", nothing.head);

    let missing = world.get_as(&world.cookie, &format!("{RESULTS}/99")).await;
    assert_eq!(missing.status, 404);
}

#[tokio::test]
async fn members_only_read_and_other_sites_are_refused() {
    let world = World::start().await;
    world
        .done(
            DEFINITIONS,
            &definition("version", "git\r\n--version", "form-definition-1"),
        )
        .await;
    let member = world.member().await;

    for path in [PAGE, RESULTS] {
        let seen = world.get_as(&member, path).await;
        assert_eq!(seen.status, 200, "{}", seen.body);
        assert!(
            !seen
                .body
                .contains("method=\"post\" action=\"/p/TRK/validation")
        );
    }
    assert!(world.get_as(&member, PAGE).await.body.contains("version"));

    let add = definition("other", "git", "form-definition-2");
    let rule = [("trigger", "manual"), ("definition", "version")];
    let run = [("number", "1"), ("definition", "1")];
    let remove = format!("{DEFINITIONS}/1/remove");
    let save = format!("{DEFINITIONS}/1/save");
    for (path, fields) in [
        (DEFINITIONS, &add[..]),
        (save.as_str(), &add[..]),
        (remove.as_str(), &[][..]),
        (RULES, &rule[..]),
        (RUN, &run[..]),
    ] {
        let resp = world.post_as(&member, ORIGIN, path, fields).await;
        assert_eq!(resp.status, 403, "{path}: {}", resp.body);
        let foreign = ("Origin", "http://evil.example");
        let resp = world.post_as(&world.cookie, foreign, path, fields).await;
        assert_eq!(resp.status, 403, "{path}: {}", resp.body);
    }
    assert_eq!(world.count("SELECT COUNT(*) FROM test_definition").await, 1);
    assert_eq!(
        world.count("SELECT COUNT(*) FROM validation_policy").await,
        0
    );

    let signed_out = send(world.addr, "GET", PAGE, &[], "").await;
    assert_eq!(signed_out.status, 303);
}
