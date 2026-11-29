//! The ideas pages: the list and one idea, their forms, what an assistant
//! added, escaping of typed text, and refusals.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::idea_planning::{self, Breakdown, Coverage, Size, Task};
use aurora_store::ideas::{self, RequirementKind};
use aurora_store::{Store, idea_delivery, projects};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const HOSTILE: &str = "<script>alert(\"x\")</script>";
const ESCAPED: &str = "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;";

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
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
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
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

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn encode(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Server {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A running server with its owner signed in and the project WEB.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(aurora::serve(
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
            &[FORM],
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let cookie = resp
            .header("set-cookie")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let server = Server {
            addr,
            store,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        };
        server
            .api("/projects", json!({"key": "WEB", "name": "Website"}))
            .await;
        server
    }

    /// A successful POST to the API as the owner.
    async fn api(&self, path: &str, body: Value) -> Value {
        let resp = send(
            self.addr,
            "POST",
            &format!("/api/v1{path}"),
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        assert!(matches!(resp.status, 200 | 201), "{}", resp.body);
        serde_json::from_str(&resp.body).unwrap()
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let headers = [
            ("Cookie", self.cookie.as_str()),
            ("Origin", "http://localhost"),
            FORM,
        ];
        send(self.addr, "POST", path, &headers, &encode(fields)).await
    }

    /// A form that must be accepted; the answer leads back to a page.
    async fn done(&self, path: &str, fields: &[(&str, &str)]) -> String {
        let resp = self.post(path, fields).await;
        assert_eq!(resp.status, 303, "{path}: {}", resp.body);
        resp.header("location").unwrap().to_string()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// A signed-in person who is not the owner: the user id and the cookie.
    async fn member(&self, name: &'static str) -> (i64, String) {
        let (id, token) = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [name],
                )?;
                let id = tx.last_insert_rowid();
                let session = aurora_store::auth::open_session(tx, aurora_store::now_millis(), id)?;
                Ok((id, session.token))
            })
            .await
            .unwrap();
        let (cookie_name, _) = self.cookie.split_once('=').unwrap();
        (id, format!("{cookie_name}={token}"))
    }

    /// Stage, version and approved version, as the API reads them.
    async fn state(&self, number: i64) -> (String, i64, Option<i64>) {
        let resp = self
            .page(&format!("/api/v1/projects/WEB/ideas/{number}"))
            .await;
        let idea: Value = serde_json::from_str(&resp.body).unwrap();
        (
            idea["stage"].as_str().unwrap().to_string(),
            idea["version"].as_i64().unwrap(),
            idea["approved_version"].as_i64(),
        )
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("server stops")
                .unwrap()
                .unwrap();
        }
    }
}

/// Accepts a one-task breakdown of idea 1 for its must requirement, which no
/// request can propose yet.
async fn deliver(server: &Server) {
    server
        .store
        .write(|tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            if projects::list_issue_types(tx, "WEB")?.is_empty() {
                projects::create_issue_type(tx, 1, &owner, "WEB", "Task")?;
            }
            let idea = ideas::get_idea(tx, "WEB", 1)?;
            let must = idea
                .requirements
                .iter()
                .find(|r| r.kind == RequirementKind::Must)
                .map(|r| r.id)
                .expect("a must requirement");
            let breakdown = Breakdown {
                tasks: vec![Task {
                    key: "csv".into(),
                    title: "Write the file".into(),
                    goal: "A goal".into(),
                    done_when: "It works".into(),
                    size: Size::Small,
                    depends_on: Vec::new(),
                }],
                coverage: vec![Coverage {
                    requirement_id: must,
                    tasks: vec!["csv".into()],
                }],
                ..Breakdown::default()
            };
            let version = idea.idea.version;
            let proposal = idea_planning::propose(tx, 2, &owner, "WEB", 1, version, breakdown)?;
            idea_delivery::accept(tx, 3, &owner, "WEB", 1, proposal.id)
        })
        .await
        .unwrap();
}

/// Where `first` and `second` start in `page`, which must hold both.
fn order(page: &str, first: &str, second: &str) -> bool {
    page.find(first).expect(first) < page.find(second).expect(second)
}

#[tokio::test]
async fn ideas_are_created_and_listed_with_stage_next_actor_and_progress() {
    let server = Server::start().await;
    let empty = server.page("/p/WEB/ideas").await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("No ideas yet"));
    assert!(empty.body.contains("href=\"/p/WEB/ideas\""));
    assert!(empty.body.contains("name=\"viewport\""));
    assert_eq!(server.page("/p/NOPE/ideas").await.status, 404);
    assert_eq!(server.page("/p/WEB/ideas/1").await.status, 404);

    // Sending the same form twice makes one idea and leads to it both times.
    let new = [
        ("title", HOSTILE),
        ("body", HOSTILE),
        ("request_id", "form-new-1"),
    ];
    for _ in 0..2 {
        let to = server.done("/p/WEB/ideas", &new).await;
        assert_eq!(to, "/p/WEB/ideas/1?done=created");
    }
    assert_eq!(server.count("SELECT COUNT(*) FROM idea").await, 1);

    // A refused form keeps what was typed and says why.
    let blank = server
        .post("/p/WEB/ideas", &[("title", " "), ("body", "kept words")])
        .await;
    assert_eq!(blank.status, 422);
    assert!(blank.body.contains("idea title must be"));
    assert!(blank.body.contains("kept words"));

    for path in ["/p/WEB/ideas", "/p/WEB/ideas/1"] {
        let page = server.page(path).await;
        assert_eq!(page.status, 200);
        assert!(page.body.contains(ESCAPED), "{path}");
        assert!(!page.body.contains("<script>"), "{path}");
        assert!(page.body.contains("Draft"), "{path}");
        assert!(page.body.contains("keep shaping the idea"), "{path}");
        assert!(page.body.contains("Not planned yet"), "{path}");
    }

    // Another site cannot send the form.
    let foreign = send(
        server.addr,
        "POST",
        "/p/WEB/ideas",
        &[
            ("Cookie", &server.cookie),
            ("Origin", "http://elsewhere.example"),
            FORM,
        ],
        &encode(&new),
    )
    .await;
    assert_eq!(foreign.status, 403);
    let signed_out = send(server.addr, "GET", "/p/WEB/ideas", &[], "").await;
    assert_eq!(signed_out.status, 303);

    // Once planned, progress counts the covered requirements, not questions.
    for (text, kind, status) in [
        ("first", "must", "covered"),
        ("second", "should", "open"),
        ("third", "question", "open"),
    ] {
        server
            .api(
                "/projects/WEB/ideas/1/requirements",
                json!({"text": text, "kind": kind, "status": status}),
            )
            .await;
    }
    server
        .store
        .write(|tx| {
            tx.execute("UPDATE idea SET stage = 'in_delivery'", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let list = server.page("/p/WEB/ideas").await.body;
    let progress = "0 of 1 must requirements covered by finished tasks \u{00b7} \
                    0 of 2 requirements have a task";
    assert!(list.contains(progress), "{list}");
    assert!(list.contains("Open questions: 1"));
    assert!(list.contains("finish the tasks"));
    let idea = server.page("/p/WEB/ideas/1").await.body;
    assert_eq!(idea.matches("Covering tasks: none linked.").count(), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn the_idea_page_edits_requirements_and_links() {
    let server = Server::start().await;
    for title in ["Offline mode", "Sync"] {
        server
            .done("/p/WEB/ideas", &[("title", title), ("body", "")])
            .await;
    }
    let at = "/p/WEB/ideas/1";
    let edit = [
        ("title", "Offline work"),
        ("body", "**On** a train\r\nand on"),
    ];
    server.done(&format!("{at}/save"), &edit).await;

    let add = format!("{at}/requirements");
    server
        .done(&add, &[("text", "Keeps changes"), ("kind", "must")])
        .await;
    server
        .done(&add, &[("text", "Which devices?"), ("kind", "question")])
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains("Offline work"));
    assert!(page.contains("<strong>On</strong>"));
    assert!(page.contains("Open questions (1)"));
    assert!(order(&page, "id=\"req-1\"", "id=\"req-2\""));
    assert!(!page.contains("Covering tasks"));

    server
        .done(&format!("{add}/2/move"), &[("direction", "up")])
        .await;
    server
        .done(&format!("{add}/2/status"), &[("status", "answered")])
        .await;
    let changed = [("text", HOSTILE), ("kind", "should"), ("status", "open")];
    let to = server.done(&format!("{add}/1/save"), &changed).await;
    assert_eq!(to, "/p/WEB/ideas/1?done=requirement#req-1");
    let page = server.page(at).await.body;
    assert!(order(&page, "id=\"req-2\"", "id=\"req-1\""));
    assert!(page.contains("Open questions (0)"));
    assert!(page.contains("data-kind=\"should\""));
    assert!(page.contains(ESCAPED));
    assert!(!page.contains("<script>"));

    let blank = [("text", "  "), ("kind", "must")];
    let refused = server.post(&add, &blank).await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("requirement text must be"));
    server.done(&format!("{add}/1/remove"), &[]).await;
    assert_eq!(
        server.count("SELECT COUNT(*) FROM idea_requirement").await,
        1
    );

    let links = format!("{at}/links");
    let depends = [("kind", "depends_on"), ("to", "2")];
    server.done(&links, &depends).await;
    assert!(server.page(at).await.body.contains("Depends on"));
    let other = server.page("/p/WEB/ideas/2").await.body;
    assert!(other.contains("Is needed by"));
    assert!(other.contains("#1 Offline work"));
    let cycle = server
        .post(
            "/p/WEB/ideas/2/links",
            &[("kind", "depends_on"), ("to", "1")],
        )
        .await;
    assert_eq!(cycle.status, 409);
    assert!(cycle.body.contains("would close a cycle"));
    server.done(&format!("{links}/1/remove"), &[]).await;
    assert!(server.page(at).await.body.contains("No links yet"));
    server.shutdown().await;
}

#[tokio::test]
async fn a_decision_names_its_version_and_a_stale_one_is_refused() {
    let server = Server::start().await;
    server
        .done("/p/WEB/ideas", &[("title", "Export"), ("body", "")])
        .await;
    let at = "/p/WEB/ideas/1";
    let add = format!("{at}/requirements");
    server
        .done(&add, &[("text", "Which format?"), ("kind", "question")])
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains("Approve version 2"), "{page}");
    assert!(page.contains("Approving records version 2"));
    assert!(page.contains("Open questions: 1. Approving does not answer them."));
    assert!(page.contains("name=\"version\" value=\"2\""));
    assert!(page.contains("Dropping closes the idea"));
    assert!(!page.contains("Confirm done"));

    // Edited after the page was read.
    server
        .done(&add, &[("text", "Writes CSV"), ("kind", "must")])
        .await;
    let decide = format!("{at}/decide");
    let stale = server
        .post(&decide, &[("stage", "approved"), ("version", "2")])
        .await;
    assert_eq!(stale.status, 409);
    assert!(stale.body.contains("the idea is at version 3, not 2"));
    assert!(stale.body.contains("Approve version 3"));
    assert_eq!(server.state(1).await, ("draft".into(), 3, None));

    let approve = [
        ("stage", "approved"),
        ("version", "3"),
        ("request_id", "form-approve-1"),
    ];
    for _ in 0..2 {
        let to = server.done(&decide, &approve).await;
        assert_eq!(to, "/p/WEB/ideas/1?done=approved");
    }
    assert_eq!(server.state(1).await, ("approved".into(), 3, Some(3)));
    let page = server.page(&format!("{at}?done=approved")).await.body;
    assert!(page.contains("The idea was approved."));
    assert!(page.contains("Approved version 3"));
    assert!(!page.contains("Approve version"));
    let list = server.page("/p/WEB/ideas").await.body;
    assert!(list.contains("plan the approved version"));

    let edit = [("title", "Export all"), ("body", "")];
    server.done(&format!("{at}/save"), &edit).await;
    let page = server.page(at).await.body;
    assert!(page.contains("Approve version 4"));
    assert!(page.contains("Version 3 is approved. The idea has been edited since."));
    server
        .done(&decide, &[("stage", "approved"), ("version", "4")])
        .await;
    assert_eq!(server.state(1).await, ("approved".into(), 4, Some(4)));

    let confirm = [("stage", "done"), ("version", "4")];
    assert_eq!(server.post(&decide, &confirm).await.status, 409);
    deliver(&server).await;
    let page = server.page(at).await.body;
    assert!(page.contains("Covering tasks:"), "{page}");
    assert!(page.contains("Confirming done becomes possible"));
    assert!(!page.contains("Confirm done</button>"));
    assert!(!page.contains("Approve version"));
    let task = server.page("/p/WEB/1").await.body;
    assert!(task.contains("Requirements served"), "{task}");
    assert!(task.contains("planned from version 4"), "{task}");

    server
        .store
        .write(|tx| {
            tx.execute(
                "UPDATE issue SET column_id = (SELECT c.id FROM \"column\" c
                     WHERE c.project_id = issue.project_id AND c.state_type = 'completed')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let list = server.page("/p/WEB/ideas").await.body;
    assert!(list.contains("confirm that the idea is done"), "{list}");
    let page = server.page(at).await.body;
    assert!(page.contains("Offered as done"));
    assert!(page.contains("Confirm done</button>"));
    server.done(&decide, &confirm).await;
    assert_eq!(server.state(1).await, ("done".into(), 4, Some(4)));
    assert!(!server.page(at).await.body.contains("/decide"));
    let drop = [("stage", "dropped"), ("version", "4")];
    assert_eq!(server.post(&decide, &drop).await.status, 409);

    server
        .done("/p/WEB/ideas", &[("title", "Import"), ("body", "")])
        .await;
    let to = server
        .done(
            "/p/WEB/ideas/2/decide",
            &[("stage", "dropped"), ("version", "1")],
        )
        .await;
    assert_eq!(to, "/p/WEB/ideas/2?done=dropped");
    assert_eq!(server.state(2).await, ("dropped".into(), 1, None));
    let page = server.page("/p/WEB/ideas/2").await.body;
    assert!(!page.contains("/decide"));
    server.shutdown().await;
}

#[tokio::test]
async fn only_the_owner_or_an_approver_decides() {
    let server = Server::start().await;
    server
        .done("/p/WEB/ideas", &[("title", "Export"), ("body", "")])
        .await;
    let at = "/p/WEB/ideas/1";
    let decide = format!("{at}/decide");
    let (mia, cookie) = server.member("mia").await;
    let as_mia = [
        ("Cookie", cookie.as_str()),
        ("Origin", "http://localhost"),
        FORM,
    ];
    let page = send(server.addr, "GET", at, &as_mia[..1], "").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Only the owner or an approver"));
    assert!(!page.body.contains("/decide"));
    for stage in ["approved", "dropped", "done"] {
        let body = encode(&[("stage", stage), ("version", "1")]);
        let refused = send(server.addr, "POST", &decide, &as_mia, &body).await;
        assert_eq!(refused.status, 403, "{stage}: {}", refused.body);
    }

    let user = server.api("/users", json!({"name": "helper-bot"})).await;
    let key = server
        .api(
            "/keys",
            json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
        )
        .await;
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());
    let as_bot = [
        ("Authorization", bearer.as_str()),
        ("Origin", "http://localhost"),
        FORM,
    ];
    let body = encode(&[("stage", "approved"), ("version", "1")]);
    let refused = send(server.addr, "POST", &decide, &as_bot, &body).await;
    assert!(matches!(refused.status, 401 | 403), "{}", refused.body);
    assert_eq!(server.state(1).await, ("draft".into(), 1, None));

    let granted = send(
        server.addr,
        "PUT",
        &format!("/api/v1/projects/WEB/idea-approvers/{mia}"),
        &[("Cookie", &server.cookie), ("X-Requested-With", "aurora")],
        "",
    )
    .await;
    assert_eq!(granted.status, 200, "{}", granted.body);
    let page = send(server.addr, "GET", at, &as_mia[..1], "").await;
    assert!(page.body.contains("Approve version 1"));
    let approved = send(server.addr, "POST", &decide, &as_mia, &body).await;
    assert_eq!(approved.status, 303, "{}", approved.body);
    assert_eq!(server.state(1).await, ("approved".into(), 1, Some(1)));
    server.shutdown().await;
}

#[tokio::test]
async fn the_idea_graph_shows_links_and_filters_by_stage() {
    let server = Server::start().await;
    let graph = "/p/WEB/ideas/graph";
    let empty = server.page(graph).await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("This project has no ideas yet."));
    assert_eq!(server.page("/p/NOPE/ideas/graph").await.status, 404);
    assert_eq!(send(server.addr, "GET", graph, &[], "").await.status, 303);

    for title in [HOSTILE, "Sync", "Search"] {
        server
            .done("/p/WEB/ideas", &[("title", title), ("body", "")])
            .await;
    }
    server
        .done(
            "/p/WEB/ideas/1/links",
            &[("kind", "depends_on"), ("to", "2")],
        )
        .await;
    server
        .done(
            "/p/WEB/ideas/3/links",
            &[("kind", "conflicts_with"), ("to", "2")],
        )
        .await;
    server
        .done(
            "/p/WEB/ideas/2/decide",
            &[("stage", "approved"), ("version", "1")],
        )
        .await;

    for path in [graph.to_string(), format!("{graph}?stage=")] {
        let page = server.page(&path).await.body;
        assert!(page.contains("Ideas: 3, links: 2."), "{page}");
        assert!(page.contains(ESCAPED));
        assert!(!page.contains("<script>"));
        assert!(page.contains("depends on"));
        assert!(page.contains("conflicts with"));
        assert!(page.contains("gedge-conflict"));
        assert!(page.contains("href=\"/p/WEB/ideas/3\""));
    }

    let approved = server.page(&format!("{graph}?stage=approved")).await.body;
    assert!(approved.contains("Ideas: 1, links: 0."), "{approved}");
    assert!(approved.contains("Links to ideas the filter hides: 2."));
    assert!(approved.contains("#2 Sync"));
    assert!(!approved.contains("#3 Search"));
    let draft = server.page(&format!("{graph}?stage=draft")).await.body;
    assert!(draft.contains("Ideas: 2, links: 0."), "{draft}");
    assert!(!draft.contains("#2 Sync"));
    let done = server.page(&format!("{graph}?stage=done")).await.body;
    assert!(done.contains("No ideas are in this stage."));
    server.shutdown().await;
}

#[tokio::test]
async fn an_assistants_additions_show_their_author() {
    let server = Server::start().await;
    server
        .done("/p/WEB/ideas", &[("title", "Search"), ("body", "")])
        .await;
    let user = server.api("/users", json!({"name": "helper-bot"})).await;
    let key = server
        .api(
            "/keys",
            json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
        )
        .await;
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());
    let added = send(
        server.addr,
        "POST",
        "/api/v1/projects/WEB/ideas/1/requirements",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        &json!({"text": "Finds typos", "kind": "should"}).to_string(),
    )
    .await;
    assert_eq!(added.status, 201, "{}", added.body);
    let page = server.page("/p/WEB/ideas/1").await.body;
    assert!(page.contains("by helper-bot"), "{page}");
    assert_eq!(page.matches("chip-assistant").count(), 1);
    assert!(page.contains("by owner"));
    server.shutdown().await;
}
