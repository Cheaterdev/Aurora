//! Ideas on the initiatives pages: the list with its stages, the page of a
//! planned initiative and its forms, what an assistant added, escaping of typed
//! text, refusals, and the old idea addresses.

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

    /// A page as its reader gets it: an old idea address is followed to the
    /// initiative it leads to, keeping the query.
    async fn page(&self, path: &str) -> Resp {
        let cookie = [("Cookie", self.cookie.as_str())];
        let resp = send(self.addr, "GET", path, &cookie, "").await;
        match resp.header("location") {
            Some(to) if to.starts_with("/p/WEB/initiatives/") => {
                let query = path.find('?').map_or("", |at| &path[at..]);
                send(self.addr, "GET", &format!("{to}{query}"), &cookie, "").await
            }
            _ => resp,
        }
    }

    /// An idea made over the API. In these tests idea N is initiative N.
    async fn idea(&self, title: &str) {
        self.api("/projects/WEB/ideas", json!({"title": title}))
            .await;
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
                    team: "owner".into(),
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

/// The heading of the open questions with their number.
fn questions(n: usize) -> String {
    format!("Open questions<span class=\"badge\" data-variant=\"secondary\">{n}</span>")
}

/// Where `first` and `second` start in `page`, which must hold both.
fn order(page: &str, first: &str, second: &str) -> bool {
    page.find(first).expect(first) < page.find(second).expect(second)
}

#[tokio::test]
async fn a_sketch_is_approved_planned_and_its_proposal_accepted() {
    let server = Server::start().await;
    let list = "/p/WEB/initiatives";
    let at = "/p/WEB/initiatives/1";
    let empty = server.page(list).await.body;
    assert!(empty.contains("No initiatives yet"), "{empty}");
    assert!(empty.contains("name=\"viewport\""));
    assert!(!empty.contains("/p/WEB/ideas"));

    // A title and a few lines make a sketch.
    server
        .api(
            "/projects/WEB/initiatives",
            json!({"name": HOSTILE, "description": HOSTILE, "status": "proposed"}),
        )
        .await;
    for path in [list, at] {
        let page = server.page(path).await;
        assert_eq!(page.status, 200);
        assert!(page.body.contains(ESCAPED), "{path}");
        assert!(!page.body.contains("<script>"), "{path}");
        assert!(page.body.contains("sketch") || page.body.contains("Sketch"));
    }
    server
        .api(
            "/projects/WEB/initiatives/1/requirements",
            json!({"text": "Writes a CSV file", "kind": "must"}),
        )
        .await;
    server
        .api(
            "/projects/WEB/initiatives/1/requirements",
            json!({"text": "Which separator?", "kind": "question"}),
        )
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains(&questions(1)), "{page}");
    assert!(page.contains("data-action=\"approve-initiative\""));
    // Its forms go through the script; there is no idea to post them to yet.
    for part in [
        "data-form=\"initiative-answer\"",
        "data-question=\"Which separator?\"",
        "data-action=\"status-initiative-requirement\"",
        "data-fill-text=\"Writes a CSV file\"",
    ] {
        assert!(page.contains(part), "{part}: {page}");
    }
    assert!(!page.contains("/p/WEB/ideas"));
    assert!(!page.contains("id=\"proposal\""));

    // With a planner on, the approved sketch is planned as an idea.
    server
        .api("/projects/WEB/issue-types", json!({"name": "Task"}))
        .await;
    server
        .api(
            "/agents",
            json!({"name": "planner", "command": "no-such-planner", "projects": ["WEB"]}),
        )
        .await;
    server
        .api(
            "/projects/WEB/workflows",
            json!({"definition": {
                "name": "plan",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "plan", "role": "Planner", "agent": "planner",
                           "message": "Plan the idea below.",
                           "rights": ["read", "plan_ideas"]}],
                "links": [{"key": "approved", "on": "initiative.approved", "settle_seconds": 600,
                           "action": {"kind": "start_node"}, "to": "plan"}],
            }}),
        )
        .await;
    server
        .api("/projects/WEB/workflows/plan/enable", json!({}))
        .await;
    let version = api_get(&server, "/projects/WEB/initiatives/1").await["version"]
        .as_i64()
        .expect("a version");
    server
        .api(
            "/projects/WEB/initiatives/1/approve",
            json!({"version": version}),
        )
        .await;
    let (_, version, _) = server.state(1).await;
    server
        .api(
            "/projects/WEB/initiatives/1/proposal",
            json!({
                "version": version,
                "tasks": [{"key": "csv", "title": "Write the file", "goal": "A file is written",
                           "done_when": "A CSV opens", "size": "small", "team": "owner"}],
                "coverage": [{"requirement_id": 1, "tasks": ["csv"]}]
            }),
        )
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains("Proposed plan"), "{page}");
    assert!(page.contains("Write the file"));
    assert!(page.contains("id=\"requirements\""));
    // The stage follows planning, so the page offers no control to set it.
    assert!(!page.contains("data-action=\"delete-initiative\""));
    assert!(!page.contains("data-field=\"status\""));

    let proposal = api_get(&server, "/projects/WEB/initiatives/1/proposal").await;
    let id = proposal["proposal"]["id"]
        .as_i64()
        .expect("an id")
        .to_string();
    let to = server
        .done("/p/WEB/ideas/1/proposal/accept", &[("proposal_id", &id)])
        .await;
    assert_eq!(to, "/p/WEB/initiatives/1?done=accepted");
    assert_eq!(server.state(1).await.0, "in_delivery");
    let page = server.page(&to).await.body;
    assert!(page.contains("The plan was accepted"), "{page}");
    assert!(page.contains("data-task=\""));
    let listed = server.page(list).await.body;
    assert!(listed.contains("In progress"), "{listed}");
    server.shutdown().await;
}

#[tokio::test]
async fn old_idea_addresses_lead_to_the_initiative() {
    let server = Server::start().await;
    server
        .api("/projects/WEB/initiatives", json!({"name": "Unrelated"}))
        .await;
    server.idea("Export").await;
    let cookie = [("Cookie", server.cookie.as_str())];
    for (from, to) in [
        ("/p/WEB/ideas", "/p/WEB/initiatives"),
        ("/p/WEB/ideas/graph", "/p/WEB/initiatives"),
        ("/p/WEB/ideas/1", "/p/WEB/initiatives/2"),
    ] {
        let resp = send(server.addr, "GET", from, &cookie, "").await;
        assert_eq!(resp.status, 303, "{from}: {}", resp.body);
        assert_eq!(resp.header("location"), Some(to), "{from}");
        let signed_out = send(server.addr, "GET", from, &[], "").await;
        assert_eq!(signed_out.status, 303);
        assert!(
            !signed_out
                .header("location")
                .unwrap()
                .contains("initiatives")
        );
    }
    assert_eq!(server.page("/p/WEB/ideas/9").await.status, 404);
    server.shutdown().await;
}

#[tokio::test]
async fn a_planned_initiative_shows_stage_next_actor_and_progress() {
    let server = Server::start().await;
    server.idea(HOSTILE).await;
    let page = server.page("/p/WEB/ideas/1").await.body;
    assert!(page.contains(ESCAPED));
    assert!(!page.contains("<script>"));
    assert!(page.contains("Next: approve this sketch"), "{page}");
    assert!(page.contains("No cards yet"));

    // Another site cannot send a form.
    let foreign = send(
        server.addr,
        "POST",
        "/p/WEB/ideas/1/save",
        &[
            ("Cookie", &server.cookie),
            ("Origin", "http://elsewhere.example"),
            FORM,
        ],
        &encode(&[("title", "Taken"), ("body", "")]),
    )
    .await;
    assert_eq!(foreign.status, 403);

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
            tx.execute("UPDATE idea_record SET stage = 'in_delivery'", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let idea = server.page("/p/WEB/ideas/1").await.body;
    assert!(idea.contains("0 of 1 must done"), "{idea}");
    assert!(idea.contains(&questions(1)));
    assert!(idea.contains("Next: finish the cards"));
    assert_eq!(idea.matches(">no card<").count(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn the_page_edits_the_text_and_requirements() {
    let server = Server::start().await;
    server.idea("Offline mode").await;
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
    assert!(page.contains(&questions(1)));
    assert!(order(&page, "id=\"req-1\"", "id=\"req-2\""));
    assert!(!page.contains("data-task=\""));

    server
        .done(&format!("{add}/2/move"), &[("direction", "up")])
        .await;
    server
        .done(&format!("{add}/2/status"), &[("status", "answered")])
        .await;
    let changed = [("text", HOSTILE), ("kind", "should"), ("status", "open")];
    let to = server.done(&format!("{add}/1/save"), &changed).await;
    assert_eq!(to, "/p/WEB/initiatives/1?done=requirement#req-1");
    let page = server.page(at).await.body;
    assert!(order(&page, "id=\"req-2\"", "id=\"req-1\""));
    assert!(!page.contains("id=\"open-questions\""));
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
    server.shutdown().await;
}

#[tokio::test]
async fn a_decision_names_its_version_and_a_stale_one_is_refused() {
    let server = Server::start().await;
    server.idea("Export").await;
    let at = "/p/WEB/ideas/1";
    let add = format!("{at}/requirements");
    server
        .done(&add, &[("text", "Which format?"), ("kind", "question")])
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains(">Approve</button>"), "{page}");
    assert!(page.contains("1 question is still open; approving does not answer them."));
    assert!(page.contains("name=\"version\" value=\"2\""));
    assert!(page.contains("cannot be reopened"));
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
    assert!(stale.body.contains("name=\"version\" value=\"3\""));
    assert_eq!(server.state(1).await, ("draft".into(), 3, None));

    let approve = [
        ("stage", "approved"),
        ("version", "3"),
        ("request_id", "form-approve-1"),
    ];
    for _ in 0..2 {
        let to = server.done(&decide, &approve).await;
        assert_eq!(to, "/p/WEB/initiatives/1?done=approved");
    }
    assert_eq!(server.state(1).await, ("approved".into(), 3, Some(3)));
    let page = server.page(&format!("{at}?done=approved")).await.body;
    assert!(page.contains("The initiative was approved."));
    assert!(page.contains("3, approved"));
    assert!(!page.contains(">Approve</button>"));
    assert!(page.contains("Next: the planner"));

    let edit = [("title", "Export all"), ("body", "")];
    server.done(&format!("{at}/save"), &edit).await;
    let page = server.page(at).await.body;
    assert!(page.contains("Next: approve the edits"));
    assert!(page.contains("Version 3 is approved. It has been edited since."));
    server
        .done(&decide, &[("stage", "approved"), ("version", "4")])
        .await;
    assert_eq!(server.state(1).await, ("approved".into(), 4, Some(4)));

    let confirm = [("stage", "done"), ("version", "4")];
    assert_eq!(server.post(&decide, &confirm).await.status, 409);
    deliver(&server).await;
    let page = server.page(at).await.body;
    assert!(page.contains("data-task=\""), "{page}");
    assert!(page.contains("It can be confirmed done once"));
    assert!(!page.contains("Confirm done</button>"));
    assert!(!page.contains(">Approve</button>"));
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
    let page = server.page(at).await.body;
    assert!(page.contains("Next: confirm it is done"), "{page}");
    assert!(page.contains("Finished cards cover what it requires."));
    assert!(page.contains("Confirm done</button>"));
    server.done(&decide, &confirm).await;
    assert_eq!(server.state(1).await, ("done".into(), 4, Some(4)));
    assert!(!server.page(at).await.body.contains("/decide"));
    let drop = [("stage", "dropped"), ("version", "4")];
    assert_eq!(server.post(&decide, &drop).await.status, 409);

    server.idea("Import").await;
    let to = server
        .done(
            "/p/WEB/ideas/2/decide",
            &[("stage", "dropped"), ("version", "1")],
        )
        .await;
    assert_eq!(to, "/p/WEB/initiatives/2?done=dropped");
    assert_eq!(server.state(2).await, ("dropped".into(), 1, None));
    let page = server.page("/p/WEB/ideas/2").await.body;
    assert!(!page.contains("/decide"));
    server.shutdown().await;
}

#[tokio::test]
async fn only_the_owner_or_an_approver_decides() {
    let server = Server::start().await;
    server.idea("Export").await;
    let at = "/p/WEB/initiatives/1";
    let decide = "/p/WEB/ideas/1/decide".to_string();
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
    assert!(page.body.contains(">Approve</button>"));
    let approved = send(server.addr, "POST", &decide, &as_mia, &body).await;
    assert_eq!(approved.status, 303, "{}", approved.body);
    assert_eq!(server.state(1).await, ("approved".into(), 1, Some(1)));
    server.shutdown().await;
}

#[tokio::test]
async fn project_settings_hold_the_approver_list() {
    let server = Server::start().await;
    let settings = "/p/WEB/settings/approvers";
    let (mia, cookie) = server.member("mia").await;
    let id = mia.to_string();
    let page = server.page(settings).await.body;
    assert!(!page.contains("Remove approver"), "{page}");
    assert!(page.contains("Choose a person"));

    let add = [("user_id", id.as_str()), ("allowed", "true")];
    let to = server.done(settings, &add).await;
    assert_eq!(to, settings);
    let page = server.page(settings).await.body;
    assert!(
        page.contains("aria-label=\"Remove approver mia\""),
        "{page}"
    );

    // Only the owner changes the list.
    let as_mia = [
        ("Cookie", cookie.as_str()),
        ("Origin", "http://localhost"),
        FORM,
    ];
    let own = send(server.addr, "GET", settings, &as_mia[..1], "").await;
    assert!(own.body.contains("mia"));
    assert!(!own.body.contains("Remove approver"), "{}", own.body);
    let body = encode(&[("user_id", &id), ("allowed", "false")]);
    let refused = send(server.addr, "POST", settings, &as_mia, &body).await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    server
        .done(settings, &[("user_id", &id), ("allowed", "false")])
        .await;
    assert_eq!(server.count("SELECT COUNT(*) FROM idea_approver").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn an_assistants_additions_show_their_author() {
    let server = Server::start().await;
    server.idea("Search").await;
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
    assert_eq!(page.matches("data-author=\"assistant\"").count(), 1);
    assert!(page.contains("by owner"));
    server.shutdown().await;
}

/// Idea 1 with the must requirement 1, approved at version 2, and the project
/// type "Task" that its cards get.
async fn approved(server: &Server) {
    server.idea("Export").await;
    server
        .done(
            "/p/WEB/ideas/1/requirements",
            &[("text", "Writes a CSV file"), ("kind", "must")],
        )
        .await;
    server
        .done(
            "/p/WEB/ideas/1/decide",
            &[("stage", "approved"), ("version", "2")],
        )
        .await;
    server
        .api("/projects/WEB/issue-types", json!({"name": "Task"}))
        .await;
}

/// A two-task proposal of idea 1 at `version`, made over the API: its id.
async fn propose(server: &Server, version: i64) -> i64 {
    let proposal = server
        .api(
            "/projects/WEB/ideas/1/proposal",
            json!({
                "version": version,
                "tasks": [
                    {"key": "fmt", "title": "Choose the columns", "goal": "Columns are fixed",
                     "done_when": "The column list is written down", "size": "small",
                     "team": "owner"},
                    {"key": "csv", "title": "Write the file", "goal": "A file is written",
                     "done_when": "A CSV opens in a spreadsheet", "size": "medium", "team": "owner",
                     "depends_on": ["fmt"]}
                ],
                "coverage": [{"requirement_id": 1, "tasks": ["fmt", "csv"]}]
            }),
        )
        .await;
    assert!(
        proposal["problems"].as_array().unwrap().is_empty(),
        "{proposal}"
    );
    proposal["id"].as_i64().unwrap()
}

async fn api_get(server: &Server, path: &str) -> Value {
    let resp = server.page(&format!("/api/v1{path}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    serde_json::from_str(&resp.body).unwrap()
}

#[tokio::test]
async fn a_proposal_shows_its_tasks_and_is_accepted_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    let at = "/p/WEB/ideas/1";
    assert!(!server.page(at).await.body.contains("id=\"proposal\""));
    let id = propose(&server, 2).await;

    let page = server.page(at).await.body;
    assert!(page.contains("Proposed plan"), "{page}");
    assert!(page.contains("By owner, from version 2"));
    assert!(order(&page, "Choose the columns", "Write the file"));
    assert!(page.contains("A CSV opens in a spreadsheet"));
    assert!(page.contains("Medium"));
    assert!(page.contains("<dt>Team</dt><dd>owner</dd>"), "{page}");
    // The dependency reads as the other card's place in the list.
    assert!(page.contains(">after 1<"), "{page}");
    assert!(page.contains("Writes a CSV file"));
    assert!(page.contains("Accept plan"));
    assert!(page.contains("Send the plan back"));

    let accept = format!("{at}/proposal/accept");
    let id_text = id.to_string();
    let form = [
        ("proposal_id", id_text.as_str()),
        ("request_id", "accept-1"),
    ];
    for _ in 0..2 {
        let to = server.done(&accept, &form).await;
        assert_eq!(to, "/p/WEB/initiatives/1?done=accepted");
    }
    // The same result as the API: accepted, two cards, the idea in delivery.
    let planned = api_get(&server, "/projects/WEB/ideas/1/proposal").await;
    assert_eq!(planned["proposal"]["accepted_by"], 1);
    assert_eq!(planned["cards"].as_array().unwrap().len(), 2);
    assert_eq!(server.state(1).await, ("in_delivery".into(), 2, Some(2)));
    let page = server.page(&format!("{at}?done=accepted")).await.body;
    assert!(page.contains("The plan was accepted"));
    assert!(!page.contains("id=\"proposal\""));
    assert!(page.contains("data-task=\""));

    // A proposal that is not the current one is refused with the API's reason.
    let stale = server.post(&accept, &[("proposal_id", "99")]).await;
    assert_eq!(stale.status, 409);
    assert!(stale.body.contains("this is not the current proposal"));
    server.shutdown().await;
}

#[tokio::test]
async fn a_proposal_is_refused_with_a_reason_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    let id = propose(&server, 2).await.to_string();
    let refuse = "/p/WEB/ideas/1/proposal/refuse";

    let blank = server
        .post(refuse, &[("proposal_id", &id), ("reason", "  ")])
        .await;
    assert_eq!(blank.status, 422, "{}", blank.body);
    assert!(blank.body.contains("a reason must be"));
    assert_eq!(server.state(1).await.0, "breakdown_proposed");

    let reason = [
        ("proposal_id", id.as_str()),
        ("reason", "One task is enough"),
    ];
    let to = server.done(refuse, &reason).await;
    assert_eq!(to, "/p/WEB/initiatives/1?done=refused");
    assert_eq!(server.state(1).await.0, "planning");
    let planned = api_get(&server, "/projects/WEB/ideas/1/proposal").await;
    assert_eq!(
        planned["proposal"]["problems"],
        json!(["One task is enough"])
    );
    let page = server.page("/p/WEB/ideas/1").await.body;
    assert!(page.contains("Last plan, sent back"), "{page}");
    assert!(page.contains("One task is enough"));
    assert!(!page.contains("Accept plan"));
    server.shutdown().await;
}

#[tokio::test]
async fn open_questions_are_answered_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    server
        .api(
            "/projects/WEB/ideas/1/questions",
            json!({"version": 2, "questions": ["Which separator?", HOSTILE]}),
        )
        .await;
    assert_eq!(server.state(1).await.0, "needs_answers");
    let at = "/p/WEB/ideas/1";
    let page = server.page(at).await.body;
    assert!(page.contains(&questions(2)));
    assert_eq!(page.matches("/answer\"").count(), 2);
    assert!(page.contains(ESCAPED));
    assert!(!page.contains("<script>"));

    let to = server
        .done(
            &format!("{at}/requirements/2/answer"),
            &[("answer", "A semicolon")],
        )
        .await;
    assert_eq!(to, "/p/WEB/initiatives/1?done=answered#open-questions");
    let idea = api_get(&server, "/projects/WEB/ideas/1").await;
    assert_eq!(idea["requirements"][1]["status"], "answered");
    assert_eq!(
        idea["requirements"][1]["text"],
        "Which separator?\n\nAnswer: A semicolon"
    );
    assert_eq!(idea["stage"], "needs_answers");
    let again = server
        .post(&format!("{at}/requirements/2/answer"), &[("answer", "x")])
        .await;
    assert_eq!(again.status, 409);

    // Without an answer the question is only marked answered; the last one
    // sends the idea back to the planner, as the API does.
    server
        .done(&format!("{at}/requirements/3/answer"), &[("answer", "")])
        .await;
    let idea = api_get(&server, "/projects/WEB/ideas/1").await;
    assert_eq!(idea["requirements"][2]["text"], HOSTILE);
    assert_eq!(idea["stage"], "planning");
    assert!(!server.page(at).await.body.contains("id=\"open-questions\""));
    server.shutdown().await;
}

#[tokio::test]
async fn the_difference_to_the_planned_version_shows_after_an_edit() {
    let server = Server::start().await;
    approved(&server).await;
    let id = propose(&server, 2).await.to_string();
    server
        .done("/p/WEB/ideas/1/proposal/accept", &[("proposal_id", &id)])
        .await;
    let at = "/p/WEB/ideas/1";
    assert!(!server.page(at).await.body.contains("id=\"difference\""));

    let reword = [
        ("text", "Writes a TSV file"),
        ("kind", "must"),
        ("status", "open"),
    ];
    server
        .done(&format!("{at}/requirements/1/save"), &reword)
        .await;
    server
        .done(
            &format!("{at}/requirements"),
            &[("text", "Opens in a spreadsheet"), ("kind", "should")],
        )
        .await;
    let idea = api_get(&server, "/projects/WEB/ideas/1").await;
    assert_eq!(idea["stage"], "planning");
    let difference = &idea["difference"];
    let page = server.page(at).await.body;
    assert!(page.contains("Changed since it was planned"), "{page}");
    assert!(page.contains(&format!(
        "The cards were made from version {}; it is at version {} now.",
        difference["from_version"], difference["to_version"]
    )));
    assert!(page.contains("<del>Writes a CSV file</del>"));
    assert!(page.contains("<ins>Writes a TSV file</ins>"));
    assert!(page.contains("Added"));
    assert!(page.contains("Opens in a spreadsheet"));
    for card in difference["affected"].as_array().unwrap() {
        let issue = card["issue"].as_str().unwrap();
        assert!(
            page.contains(&format!("data-affected=\"{issue}\"")),
            "{issue}"
        );
    }
    assert_eq!(difference["affected"].as_array().unwrap().len(), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn a_dropped_ideas_open_cards_are_decided_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    let id = propose(&server, 2).await.to_string();
    server
        .done("/p/WEB/ideas/1/proposal/accept", &[("proposal_id", &id)])
        .await;
    let at = "/p/WEB/ideas/1";
    server
        .done(
            &format!("{at}/decide"),
            &[("stage", "dropped"), ("version", "2")],
        )
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains("Next: decide on 2 open cards"), "{page}");
    assert_eq!(page.matches("name=\"tasks\"").count(), 2);
    let open = api_get(&server, "/projects/WEB/ideas/1").await["open_tasks"].clone();
    let first = open[0]["number"].as_i64().unwrap().to_string();

    let decide = format!("{at}/open-tasks");
    let unchosen = server.post(&decide, &[("tasks", &first)]).await;
    assert_eq!(unchosen.status, 422);
    assert!(unchosen.body.contains("choose keep, park or remove"));
    let none = server.post(&decide, &[("choice", "keep")]).await;
    assert_eq!(none.status, 422);
    assert!(none.body.contains("tick at least one card"));

    let to = server
        .done(&decide, &[("tasks", &first), ("choice", "keep")])
        .await;
    assert_eq!(to, "/p/WEB/initiatives/1?done=open-tasks");
    let open = api_get(&server, "/projects/WEB/ideas/1").await["open_tasks"].clone();
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_ne!(open[0]["number"].as_i64().unwrap().to_string(), first);
    assert_eq!(
        server.page(at).await.body.matches("name=\"tasks\"").count(),
        1
    );

    let second = open[0]["number"].as_i64().unwrap().to_string();
    server
        .done(&decide, &[("tasks", &second), ("choice", "keep")])
        .await;
    let idea = api_get(&server, "/projects/WEB/ideas/1").await;
    assert!(idea.get("open_tasks").is_none(), "{idea}");
    assert!(!server.page(at).await.body.contains("id=\"open-cards\""));
    server.shutdown().await;
}

#[tokio::test]
async fn agents_and_members_cannot_accept_refuse_or_decide_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    let id = propose(&server, 2).await.to_string();
    let at = "/p/WEB/ideas/1";

    // A signed-in agent reaches the forms, and the store refuses it.
    let token = server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (name, kind, role) VALUES ('planner-bot', 'agent', 'agent')",
                [],
            )?;
            let id = tx.last_insert_rowid();
            let session = aurora_store::auth::open_session(tx, aurora_store::now_millis(), id)?;
            Ok(session.token)
        })
        .await
        .unwrap();
    let (cookie_name, _) = server.cookie.split_once('=').unwrap();
    let agent_cookie = format!("{cookie_name}={token}");
    let (_, member_cookie) = server.member("mia").await;
    let accept = encode(&[("proposal_id", &id)]);
    let refuse = encode(&[("proposal_id", &id), ("reason", "No")]);
    let cases = [
        (&agent_cookie, "an agent can never"),
        (&member_cookie, "approver"),
    ];
    for (cookie, why) in cases {
        let headers = [
            ("Cookie", cookie.as_str()),
            ("Origin", "http://localhost"),
            FORM,
        ];
        let page = send(
            server.addr,
            "GET",
            "/p/WEB/initiatives/1",
            &headers[..1],
            "",
        )
        .await;
        assert_eq!(page.status, 200, "{}", page.body);
        assert!(
            page.body
                .contains("Only the owner or an approver of this project can accept")
        );
        assert!(!page.body.contains("Accept plan"));
        for (path, body) in [("accept", &accept), ("refuse", &refuse)] {
            let path = format!("{at}/proposal/{path}");
            let refused = send(server.addr, "POST", &path, &headers, body).await;
            assert_eq!(refused.status, 403, "{path}: {}", refused.body);
            assert!(refused.body.contains(why), "{path}: {}", refused.body);
        }
    }
    assert_eq!(server.state(1).await.0, "breakdown_proposed");
    let planned = api_get(&server, "/projects/WEB/ideas/1/proposal").await;
    assert!(planned["proposal"]["accepted"].is_null());
    assert!(
        planned["proposal"]["problems"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // An agent's key is refused by the API the same way.
    let user = server.api("/users", json!({"name": "helper-bot"})).await;
    let key = server
        .api(
            "/keys",
            json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
        )
        .await;
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());
    let refused = send(
        server.addr,
        "POST",
        "/api/v1/projects/WEB/ideas/1/proposal/accept",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        &json!({"proposal_id": id.parse::<i64>().unwrap()}).to_string(),
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    server.shutdown().await;
}

#[tokio::test]
async fn plan_again_from_the_page_is_refused_while_the_idea_does_not_wait() {
    let server = Server::start().await;
    server
        .api("/projects/WEB/ideas", json!({"title": "Export"}))
        .await;
    let at = "/p/WEB/ideas/1/plan-again";
    // A proposed idea does not wait for its planner.
    let early = server.post(at, &[("request_id", "plan-again-1")]).await;
    assert_eq!(early.status, 409, "{}", early.body);
    assert!(
        early.body.contains("does not wait for its planner"),
        "{}",
        early.body
    );
    // An approved one waits, but no workflow that is on plans it.
    server
        .api("/projects/WEB/ideas/1/stage", json!({"stage": "approved"}))
        .await;
    let idle = server.post(at, &[("request_id", "plan-again-2")]).await;
    assert_eq!(idle.status, 409, "{}", idle.body);
    assert!(
        idle.body.contains("no workflow that is on"),
        "{}",
        idle.body
    );
    // With no failed run there is nothing to show.
    let page = server.page("/p/WEB/ideas/1").await.body;
    assert!(!page.contains("Planner needs attention"), "{page}");
    server.shutdown().await;
}

#[tokio::test]
async fn a_delivered_idea_is_evaluated_and_a_proposed_evaluation_confirmed_from_the_page() {
    let server = Server::start().await;
    approved(&server).await;
    let id = propose(&server, 2).await.to_string();
    server
        .done("/p/WEB/ideas/1/proposal/accept", &[("proposal_id", &id)])
        .await;
    let at = "/p/WEB/ideas/1";
    // Open cards: no evaluation yet.
    assert!(!server.page(at).await.body.contains("id=\"evaluation\""));

    server
        .store
        .write(|tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let column_id = projects::list_columns(tx, "WEB")?
                .into_iter()
                .find(|c| c.state_type == projects::StateType::Completed)
                .expect("a completed column")
                .id;
            for card in ideas::get_idea(tx, "WEB", 1)?.tracing.coverage[0]
                .tasks
                .iter()
                .map(|t| t.number)
            {
                let target = aurora_store::issues::MoveTarget {
                    column_id,
                    before: None,
                    after: None,
                    position: None,
                    skip_reason: None,
                };
                aurora_store::issues::move_issue(tx, 5, &owner, "WEB", card, target)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let page = server.page(at).await.body;
    assert!(
        page.contains("data-after-delivery=\"awaiting_evaluation\""),
        "{page}"
    );
    assert!(page.contains("Not evaluated yet"));
    assert!(page.contains("Write the evaluation"));
    assert!(page.contains("name=\"verdict-1\""));

    // A blank note is refused and nothing is stored.
    let blank = server
        .post(&format!("{at}/evaluation"), &[("note", "  ")])
        .await;
    assert_eq!(blank.status, 422, "{}", blank.body);
    assert_eq!(
        server.count("SELECT COUNT(*) FROM idea_evaluation").await,
        0
    );

    // The same form twice writes one note.
    let form = [
        ("note", HOSTILE),
        ("verdict-1", "partly_met"),
        ("remark-1", "Only commas"),
        ("request_id", "evaluate-1"),
    ];
    for _ in 0..2 {
        let to = server.done(&format!("{at}/evaluation"), &form).await;
        assert_eq!(to, "/p/WEB/initiatives/1?done=evaluated#evaluation");
    }
    assert_eq!(
        server.count("SELECT COUNT(*) FROM idea_evaluation").await,
        1
    );
    let page = server.page(&format!("{at}?done=evaluated")).await.body;
    assert!(page.contains("The evaluation was saved."));
    assert!(page.contains("data-after-delivery=\"evaluated\""), "{page}");
    assert!(page.contains("Written by owner"));
    assert!(page.contains("data-verdict=\"partly_met\""));
    assert!(page.contains("Only commas"));
    assert!(page.contains(ESCAPED));
    assert!(!page.contains("<script>"));

    // An agent's proposal waits for a person, who confirms it on the page.
    let proposed: i64 = server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO idea_evaluation (idea_id, idea_version, note, outcomes_json,
                     author_kind, created, created_by)
                 VALUES (1, 2, 'The agent''s view', '[]', 'assistant', 7, 1)",
                [],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .unwrap();
    let page = server.page(at).await.body;
    assert!(
        page.contains("data-after-delivery=\"evaluation_proposed\""),
        "{page}"
    );
    assert!(page.contains("Confirm evaluation"));
    let proposed = proposed.to_string();
    let to = server
        .done(
            &format!("{at}/evaluation/confirm"),
            &[("evaluation_id", &proposed)],
        )
        .await;
    assert_eq!(
        to,
        "/p/WEB/initiatives/1?done=evaluation-confirmed#evaluation"
    );
    let listed = api_get(&server, "/projects/WEB/ideas/1/evaluation").await;
    assert_eq!(listed[0]["status"], "confirmed");
    assert_eq!(listed[0]["confirmed_by"], 1);
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let page = server.page(at).await.body;
    assert!(page.contains("data-after-delivery=\"evaluated\""));
    assert!(!page.contains("Confirm evaluation"));
    server.shutdown().await;
}
