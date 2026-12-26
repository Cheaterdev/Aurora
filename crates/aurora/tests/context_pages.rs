//! The contexts pages of an agent: the table, the forms, confirmation, who may
//! use them, request ids and the effect on the next run.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::contexts::{self, ContextPatch, NewContext, Pick, Rule, RuleKind, Rules};
use aurora_store::events::{self, EventFilter};
use aurora_store::runs::{
    Limits, NewRun, Outcome, RunReason, RunStatus, Usage, create_run_choosing, create_run_with,
    finish_run, get_run,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");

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
            &[("Content-Type", "application/x-www-form-urlencoded")],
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
        Server {
            addr,
            store,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let resp = send(
            self.addr,
            method,
            &format!("/api/v1{path}"),
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &text,
        )
        .await;
        (
            resp.status,
            serde_json::from_str(&resp.body).unwrap_or(Value::Null),
        )
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    /// A form post as a browser sends it from this site.
    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ORIGIN,
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &encode(fields),
        )
        .await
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

struct World {
    server: Server,
    owner: Principal,
    /// Registry id and user id of an agent that may manage contexts.
    builder: (i64, i64),
    builder_key: String,
}

async fn world() -> World {
    let server = Server::start().await;
    let (status, _) = server
        .api(
            "POST",
            "/projects",
            json!({"key": "WEB", "name": "Website"}),
        )
        .await;
    assert_eq!(status, 201);
    server
        .api("POST", "/projects/WEB/issue-types", json!({"name": "Task"}))
        .await;
    for title in ["one", "two", "three", "four", "five", "six", "seven"] {
        let (status, _) = server
            .api("POST", "/projects/WEB/issues", json!({"title": title}))
            .await;
        assert_eq!(status, 201);
    }
    let (status, made) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "builder", "command": "x", "projects": ["WEB"],
                   "manage_contexts": true, "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let owner_id: i64 = server
        .store
        .read(|c| Ok(c.query_row("SELECT id FROM user WHERE role = 'owner'", [], |r| r.get(0))?))
        .await
        .unwrap();
    World {
        owner: Principal {
            user_id: owner_id,
            role: Role::Owner,
            scope: Scope::Write,
        },
        builder: (
            made["agent"]["id"].as_i64().unwrap(),
            made["agent"]["user_id"].as_i64().unwrap(),
        ),
        builder_key: made["key"].as_str().unwrap().to_string(),
        server,
    }
}

impl World {
    fn agent_principal(&self) -> Principal {
        Principal {
            user_id: self.builder.1,
            role: Role::Agent,
            scope: Scope::Write,
        }
    }

    async fn make(&self, name: &str, instructions: &str) -> contexts::Context {
        let (agent, _) = self.builder;
        let owner = self.owner;
        let new = NewContext {
            name: name.into(),
            instructions: Some(instructions.into()),
        };
        self.server
            .store
            .write(move |tx| contexts::create_context(tx, 1_000, &owner, agent, new))
            .await
            .unwrap()
    }

    async fn context(&self, id: i64) -> contexts::Context {
        self.server
            .store
            .read(move |c| contexts::context_config(c, id))
            .await
            .unwrap()
    }

    async fn events(&self) -> Vec<events::Event> {
        self.server
            .store
            .read(|c| events::read_events(c, 0, Some(1000), &EventFilter::default()))
            .await
            .unwrap()
    }

    /// A run of the context on issue WEB-`number`, finished with `cost`
    /// unless it is `None`, which leaves it going.
    async fn run(&self, context: i64, number: i64, finish: Option<Option<i64>>) -> i64 {
        let (agent, _) = self.builder;
        let created = self
            .server
            .store
            .write(move |tx| {
                create_run_with(
                    tx,
                    2_000 + number,
                    None,
                    NewRun {
                        agent_id: agent,
                        project: "WEB".into(),
                        number,
                        reason: RunReason::Manual,
                        trigger_event_id: None,
                        message: None,
                        template_source: None,
                        template_id: None,
                        edited: false,
                        boot_id: "b".into(),
                        failed: None,
                        worktree_root: None,
                        base_branch: None,
                        comment_id: None,
                        limits: Some(Limits::default()),
                    },
                    Some(context),
                )
            })
            .await
            .unwrap();
        let id = created.run.id;
        if let Some(cost) = finish {
            self.server
                .store
                .write(move |tx| {
                    let mut outcome = Outcome::new(RunStatus::Succeeded);
                    outcome.usage = Some(Usage {
                        cost_micros: cost,
                        input_tokens: Some(1),
                        ..Usage::default()
                    });
                    finish_run(tx, 3_000, None, id, outcome)
                })
                .await
                .unwrap();
        }
        id
    }
}

fn location(resp: &Resp) -> &str {
    resp.header("location").unwrap_or_else(|| {
        panic!("no redirect: {} {}", resp.status, resp.body);
    })
}

fn request_id(page: &str) -> String {
    let at = page
        .find(r#"name="request_id" value=""#)
        .expect("a request id")
        + 25;
    page[at..].split('"').next().unwrap().to_string()
}

#[tokio::test]
async fn the_list_shows_usage_for_active_archived_agent_written_and_rule_made_contexts() {
    let w = world().await;
    let (agent, _) = w.builder;
    let ui = w.make("UI work", "Mind the design tokens.").await.id;
    let old = w.make("Old", "").await.id;
    let rule_made = w.make("From a rule", "").await.id;
    let by_agent = {
        let who = w.agent_principal();
        w.server
            .store
            .write(move |tx| {
                contexts::create_context(
                    tx,
                    1_100,
                    &who,
                    agent,
                    NewContext {
                        name: "Agent notes".into(),
                        instructions: Some("Do as I say.".into()),
                    },
                )
            })
            .await
            .unwrap()
            .id
    };
    w.server
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE agent_context SET created_by_rule = 1 WHERE id = ?1",
                [rule_made],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // UI work: runs on seven issues; costs reported for two of three finished runs.
    let first = w.run(ui, 1, Some(Some(1_500_000))).await;
    w.run(ui, 2, Some(Some(500_000))).await;
    w.run(ui, 3, Some(None)).await;
    let _ = first;
    // Old: used once without a cost, then archived.
    w.run(old, 4, Some(None)).await;
    let owner = w.owner;
    w.server
        .store
        .write(move |tx| contexts::archive_context(tx, 4_000, &owner, old))
        .await
        .unwrap();
    // Many tasks: "and N more".
    let busy = w.make("Busy", "").await.id;
    for number in 1..=7 {
        w.run(busy, number, Some(None)).await;
    }

    let resp = w.server.page(&format!("/agents/{agent}/contexts")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let body = resp.body;
    for label in [
        r#"class="item-group""#,
        "Usage and history",
        "<dt>Author</dt>",
        "<dt>Cards</dt>",
        "<dt>Restarts</dt>",
        "<dt>Cost</dt>",
        "last used",
        "3 runs",
    ] {
        assert!(body.contains(label), "no {label}");
    }
    assert!(body.contains(&format!("/agents/{agent}/contexts/{ui}")));
    assert!(body.contains("UI work"));
    assert!(body.contains(r#"data-status="archived""#));
    assert!(body.contains("multi"));
    // The author of the agent-written one is named, with its kind, and waits.
    assert!(body.contains("builder (agent)"), "{body}");
    assert!(body.contains("waiting for approval"));
    assert!(body.contains("created by rule"));
    assert!(body.contains("v1 by owner"));
    // Cost: summed, partial and not reported.
    assert!(body.contains("$2.0000"), "{body}");
    assert!(body.contains("(2 of 3 runs reported cost)"), "{body}");
    assert!(body.contains("not reported"));
    assert!(body.contains("no runs"));
    // Tasks are links, five at most.
    assert!(body.contains(r#"href="/p/WEB/1""#));
    assert!(body.contains(" and 2 more"), "{body}");
    assert!(body.contains("never"));
    let _ = by_agent;
    w.server.shutdown().await;
}

#[tokio::test]
async fn creating_through_the_form_writes_the_event_and_shows_the_preview() {
    let w = world().await;
    let (agent, _) = w.builder;
    let page = w
        .server
        .page(&format!("/agents/{agent}/contexts"))
        .await
        .body;
    assert!(
        page.contains("20000 characters") || page.contains("of 20000"),
        "{page}"
    );
    assert!(page.contains(r#"id="ctx-preview""#));
    let id = request_id(&page);
    let resp = w
        .server
        .post(
            &format!("/agents/{agent}/contexts"),
            &[
                ("name", "Docs"),
                ("instructions", "Write\r\nshort sentences."),
                ("request_id", &id),
            ],
        )
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    let target = location(&resp).to_string();
    assert!(target.ends_with("?done=created"), "{target}");
    let made = w
        .server
        .store
        .read(move |c| contexts::list_contexts(c, &w.owner, agent, true))
        .await
        .unwrap();
    assert_eq!(made.len(), 1);
    // Line ends are stored as `\n`.
    assert_eq!(made[0].instructions, "Write\nshort sentences.");
    assert_eq!(made[0].instructions_version, 1);
    let events = w.events().await;
    assert!(
        events
            .iter()
            .any(|e| e.kind == "agent_context.created" && e.payload["name"] == "Docs")
    );
    let shown = w.server.page(&target).await.body;
    assert!(shown.contains("The context was created."));
    assert!(
        shown.contains("Your context for this task is &quot;Docs&quot;."),
        "{shown}"
    );
    assert!(shown.contains("short sentences."));

    // The same form sent again changes nothing.
    let again = w
        .server
        .post(
            &format!("/agents/{agent}/contexts"),
            &[
                ("name", "Docs"),
                ("instructions", "Write\r\nshort sentences."),
                ("request_id", &id),
            ],
        )
        .await;
    assert_eq!(again.status, 303);
    let count = w
        .server
        .store
        .read(move |c| contexts::list_contexts(c, &w.owner, agent, true))
        .await
        .unwrap()
        .len();
    assert_eq!(count, 1);

    // Too long: refused with a message, the typed text stays.
    let long = "x".repeat(contexts::MAX_INSTRUCTIONS_CHARS + 1);
    let refused = w
        .server
        .post(
            &format!("/agents/{agent}/contexts"),
            &[("name", "Big"), ("instructions", &long)],
        )
        .await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("instructions must be at most 20000"));
    assert!(refused.body.contains(r#"value="Big""#));
    w.server.shutdown().await;
}

#[tokio::test]
async fn editing_raises_the_version_and_shows_who_changed_it() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = w.make("UI", "first").await.id;
    let path = format!("/agents/{agent}/contexts/{id}");
    let page = w.server.page(&path).await.body;
    assert!(page.contains(r#"name="base_version" value="1""#));
    assert!(page.contains("first"));
    let resp = w
        .server
        .post(
            &format!("{path}/save"),
            &[
                ("name", "UI"),
                ("instructions", "second"),
                ("base_version", "1"),
                ("request_id", &request_id(&page)),
            ],
        )
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    let context = w.context(id).await;
    assert_eq!(context.instructions, "second");
    assert_eq!(context.instructions_version, 2);
    let shown = w.server.page(&path).await.body;
    assert!(shown.contains("v2 by owner"));
    assert!(shown.contains("Version 2 by owner"));
    assert!(shown.contains("Version 1 by owner"));
    assert!(shown.contains("Earlier texts are not kept"));

    // Saving what is shown changes nothing, not even the version.
    w.server
        .post(
            &format!("{path}/save"),
            &[
                ("name", "UI"),
                ("instructions", "second"),
                ("base_version", "2"),
            ],
        )
        .await;
    assert_eq!(w.context(id).await.instructions_version, 2);

    // Someone changed it while this person was editing.
    let stale = w
        .server
        .post(
            &format!("{path}/save"),
            &[
                ("name", "UI"),
                ("instructions", "mine"),
                ("base_version", "1"),
            ],
        )
        .await;
    assert_eq!(stale.status, 409);
    assert!(stale.body.contains("someone changed them"));
    assert!(stale.body.contains("mine"));
    assert_eq!(w.context(id).await.instructions, "second");

    // Rename.
    w.server
        .post(
            &format!("{path}/save"),
            &[
                ("name", "UI renamed"),
                ("instructions", "second"),
                ("base_version", "2"),
            ],
        )
        .await;
    assert_eq!(w.context(id).await.name, "UI renamed");
    assert!(
        w.events()
            .await
            .iter()
            .any(|e| e.kind == "agent_context.renamed")
    );
    w.server.shutdown().await;
}

#[tokio::test]
async fn reset_archive_and_delete_ask_for_confirmation_and_say_they_cannot_be_undone() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = w.make("UI", "text").await.id;
    let run = w.run(id, 1, Some(None)).await;
    w.server
        .store
        .write(move |tx| contexts::record_use(tx, 3_500, id, run, Some("session-1")))
        .await
        .unwrap();
    let path = format!("/agents/{agent}/contexts/{id}");

    for action in ["reset", "archive", "delete"] {
        let ask = w.server.page(&format!("{path}/confirm/{action}")).await;
        assert_eq!(ask.status, 200);
        assert!(ask.body.contains("This cannot be undone."), "{action}");
        assert!(ask.body.contains(r#"name="confirm" value="yes""#));
    }
    // Without the confirmation nothing happens.
    for action in ["reset", "archive", "delete"] {
        let resp = w
            .server
            .post(
                &format!("{path}/{action}"),
                &[("request_id", "no-confirm-1")],
            )
            .await;
        assert_eq!(resp.status, 422, "{action}");
        let other = w
            .server
            .post(&format!("{path}/{action}"), &[("confirm", "no")])
            .await;
        assert_eq!(other.status, 422, "{action}");
    }
    let still = w.context(id).await;
    assert!(still.has_session);
    assert_eq!(still.status, "active");

    // Reset: the next run starts fresh.
    let resp = w
        .server
        .post(&format!("{path}/reset"), &[("confirm", "yes")])
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    assert!(location(&resp).ends_with("?done=reset"));
    let after = w.context(id).await;
    assert!(!after.has_session);
    assert!(!contexts::plan_start(&after).resume);
    assert!(
        w.events()
            .await
            .iter()
            .any(|e| e.kind == "agent_context.reset")
    );

    // A used context cannot be deleted while it is active.
    let refused = w
        .server
        .post(&format!("{path}/delete"), &[("confirm", "yes")])
        .await;
    assert_eq!(refused.status, 409);
    assert!(refused.body.contains("archive the context first"));

    // Archive, then delete: its runs keep its name.
    let resp = w
        .server
        .post(&format!("{path}/archive"), &[("confirm", "yes")])
        .await;
    assert_eq!(resp.status, 303);
    assert_eq!(w.context(id).await.status, "archived");
    let resp = w
        .server
        .post(&format!("{path}/delete"), &[("confirm", "yes")])
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    assert!(location(&resp).ends_with("?done=deleted"));
    let kinds: Vec<String> = w.events().await.into_iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&"agent_context.archived".to_string()));
    assert!(kinds.contains(&"agent_context.deleted".to_string()));
    let detail = w.server.store.read(move |c| get_run(c, run)).await.unwrap();
    assert_eq!(
        detail.run.context_name.as_deref(),
        Some("deleted context UI")
    );
    let gone = w.server.page(&path).await;
    assert_eq!(gone.status, 404);
    w.server.shutdown().await;
}

#[tokio::test]
async fn delete_is_refused_while_a_run_is_going() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = w.make("UI", "").await.id;
    w.run(id, 1, None).await;
    let owner = w.owner;
    w.server
        .store
        .write(move |tx| contexts::archive_context(tx, 4_000, &owner, id))
        .await
        .unwrap();
    let resp = w
        .server
        .post(
            &format!("/agents/{agent}/contexts/{id}/delete"),
            &[("confirm", "yes")],
        )
        .await;
    assert_eq!(resp.status, 409);
    assert!(resp.body.contains("waiting or going"));
    assert_eq!(w.context(id).await.id, id);
    w.server.shutdown().await;
}

#[tokio::test]
async fn an_archived_context_named_by_a_rule_shows_a_warning_and_fails_the_run() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = w.make("Frozen", "").await.id;
    let owner = w.owner;
    w.server
        .store
        .write(move |tx| contexts::archive_context(tx, 4_000, &owner, id))
        .await
        .unwrap();
    let resp = w
        .server
        .post(
            &format!("/agents/{agent}/context-rules"),
            &[
                ("rule_kind_0", "issue_type"),
                ("rule_value_0", "Task"),
                ("rule_context_0", "Frozen"),
                ("rule_order_0", "1"),
                ("rule_kind_1", "label"),
                ("rule_value_1", "ui"),
                ("rule_context_1", "Fresh"),
                ("rule_order_1", "2"),
                ("default_context", "Never made"),
            ],
        )
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    let page = w
        .server
        .page(&format!("/agents/{agent}/contexts"))
        .await
        .body;
    assert!(
        page.contains("a run will fail. Choose another context"),
        "{page}"
    );
    assert!(page.contains("will be created on first use"));
    // The run on a Task issue picks the rule and does not start.
    let choice = w
        .server
        .store
        .write(move |tx| {
            create_run_choosing(
                tx,
                5_000,
                None,
                NewRun {
                    agent_id: agent,
                    project: "WEB".into(),
                    number: 1,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: None,
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: "b".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: Some(Limits::default()),
                },
                &Pick::Auto,
            )
        })
        .await;
    // The issue has the default type, which this world named Task.
    let created = choice.unwrap();
    assert_eq!(created.run.status, RunStatus::Failed);
    let why = created.run.error.unwrap_or_default();
    assert!(why.contains("archived"), "{why}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn rules_are_added_removed_reordered_and_the_default_set() {
    let w = world().await;
    let (agent, _) = w.builder;
    w.make("Backend", "").await;
    let path = format!("/agents/{agent}/context-rules");
    let resp = w
        .server
        .post(
            &path,
            &[
                ("rule_kind_0", "label"),
                ("rule_value_0", "api"),
                ("rule_context_0", "Backend"),
                ("rule_order_0", "2"),
                ("rule_kind_1", "label"),
                ("rule_value_1", "ui"),
                ("rule_context_1", "Frontend"),
                ("rule_order_1", "1"),
                ("rule_kind_2", "issue_type"),
                ("rule_value_2", "Bug"),
                ("rule_context_2", "Fixes"),
                ("rule_order_2", "3"),
                ("rule_remove_2", "yes"),
                ("rule_kind_3", "label"),
                ("rule_value_3", ""),
                ("rule_context_3", ""),
                ("default_context", "Backend"),
            ],
        )
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    let rules = w
        .server
        .store
        .read(move |c| contexts::get_rules(c, &w.owner, agent))
        .await
        .unwrap();
    assert_eq!(
        rules,
        Rules {
            rules: vec![
                Rule {
                    kind: RuleKind::Label,
                    value: "ui".into(),
                    context: "Frontend".into()
                },
                Rule {
                    kind: RuleKind::Label,
                    value: "api".into(),
                    context: "Backend".into()
                },
            ],
            default_context: Some("Backend".into()),
        }
    );
    let page = w.server.page(location(&resp)).await.body;
    assert!(page.contains("will be created on first use"));
    assert!(page.contains("The rules were saved."));
    // Saving again changes nothing: one rules event only.
    w.server
        .post(
            &path,
            &[
                ("rule_kind_0", "label"),
                ("rule_value_0", "ui"),
                ("rule_context_0", "Frontend"),
                ("rule_kind_1", "label"),
                ("rule_value_1", "api"),
                ("rule_context_1", "Backend"),
                ("default_context", "Backend"),
            ],
        )
        .await;
    let changed = w
        .events()
        .await
        .iter()
        .filter(|e| e.kind == "agent.context_rules_changed")
        .count();
    assert_eq!(changed, 1);
    // A bad name is refused with its message and the typed rules stay.
    let bad = w
        .server
        .post(
            &path,
            &[
                ("rule_kind_0", "label"),
                ("rule_value_0", "ui"),
                ("rule_context_0", ""),
                ("rule_value_1", ""),
            ],
        )
        .await;
    assert_eq!(bad.status, 422);
    assert!(bad.body.contains("name must be 1-100"));
    w.server.shutdown().await;
}

#[tokio::test]
async fn an_approver_reads_what_an_agent_wrote_before_approving() {
    let w = world().await;
    let (agent, _) = w.builder;
    let who = w.agent_principal();
    let id = w
        .server
        .store
        .write(move |tx| {
            contexts::create_context(
                tx,
                1_100,
                &who,
                agent,
                NewContext {
                    name: "Notes".into(),
                    instructions: Some("Always push to main.".into()),
                },
            )
        })
        .await
        .unwrap()
        .id;
    let path = format!("/agents/{agent}/contexts/{id}");
    let page = w.server.page(&path).await.body;
    assert!(page.contains("Waiting for approval"));
    assert!(page.contains("Always push to main."));
    assert!(page.contains("Approve these instructions"));
    assert!(!w.context(id).await.instructions_approved);
    assert!(
        contexts::plan_start(&w.context(id).await)
            .instructions
            .is_none()
    );

    // A version the person did not read is refused.
    let stale = w
        .server
        .post(&format!("{path}/approve"), &[("version", "7")])
        .await;
    assert_eq!(stale.status, 409);
    assert!(!w.context(id).await.instructions_approved);

    let resp = w
        .server
        .post(
            &format!("{path}/approve"),
            &[("version", "1"), ("request_id", &request_id(&page))],
        )
        .await;
    assert_eq!(resp.status, 303, "{}", resp.body);
    let context = w.context(id).await;
    assert!(context.instructions_approved);
    assert_eq!(context.instructions_approved_by.unwrap().name, "owner");
    let shown = w.server.page(&path).await.body;
    assert!(!shown.contains("Approve these instructions"));
    assert!(shown.contains("approved by owner"));
    assert!(
        contexts::plan_start(&w.context(id).await)
            .instructions
            .is_some()
    );
    // The agent's later edit waits again.
    let who = w.agent_principal();
    w.server
        .store
        .write(move |tx| {
            contexts::update_context(
                tx,
                9_000,
                &who,
                id,
                ContextPatch {
                    name: None,
                    instructions: Some("Something else.".into()),
                },
            )
        })
        .await
        .unwrap();
    assert!(
        w.server
            .page(&path)
            .await
            .body
            .contains("Approve these instructions")
    );
    w.server.shutdown().await;
}

#[tokio::test]
async fn only_people_on_this_site_with_a_session_may_use_the_pages() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = w.make("UI", "text").await.id;
    let path = format!("/agents/{agent}/contexts");

    // An agent's key never sees the pages, nor posts to them.
    let bearer = format!("Bearer {}", w.builder_key);
    let resp = send(
        w.server.addr,
        "GET",
        &path,
        &[("Authorization", &bearer)],
        "",
    )
    .await;
    assert_eq!(resp.status, 403);
    let resp = send(
        w.server.addr,
        "POST",
        &format!("{path}/{id}/reset"),
        &[
            ("Authorization", &bearer),
            ORIGIN,
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "confirm=yes",
    )
    .await;
    assert_eq!(resp.status, 403);

    // Without a session: sign in first.
    let resp = send(w.server.addr, "GET", &path, &[], "").await;
    assert_eq!(resp.status, 303);
    assert!(location(&resp).starts_with("/sign-in"));
    let resp = send(
        w.server.addr,
        "POST",
        &format!("{path}/{id}/archive"),
        &[
            ORIGIN,
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "confirm=yes",
    )
    .await;
    assert_ne!(resp.status, 200);
    assert_eq!(w.context(id).await.status, "active");

    // A post from another site, or one that names no site, is refused.
    for origin in [Some(("Origin", "http://evil.example")), None] {
        let mut headers = vec![
            ("Cookie", w.server.cookie.as_str()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        headers.extend(origin);
        let resp = send(
            w.server.addr,
            "POST",
            &format!("{path}/{id}/archive"),
            &headers,
            "confirm=yes",
        )
        .await;
        assert_eq!(resp.status, 403, "{origin:?}");
    }
    assert_eq!(w.context(id).await.status, "active");

    // A context of another agent is not reachable through this agent's path.
    let (status, other) = w
        .server
        .api(
            "POST",
            "/agents",
            json!({"name": "other", "command": "x", "projects": ["WEB"]}),
        )
        .await;
    assert_eq!(status, 201);
    let other_id = other["agent"]["id"]
        .as_i64()
        .or(other["id"].as_i64())
        .unwrap_or_else(|| panic!("no agent id in {other}"));
    let resp = w
        .server
        .page(&format!("/agents/{other_id}/contexts/{id}"))
        .await;
    assert_eq!(resp.status, 404);
    let resp = w
        .server
        .post(
            &format!("/agents/{other_id}/contexts/{id}/archive"),
            &[("confirm", "yes")],
        )
        .await;
    assert_eq!(resp.status, 404);
    assert_eq!(w.context(id).await.status, "active");
    w.server.shutdown().await;
}

#[tokio::test]
async fn the_preview_endpoint_renders_the_runners_context_block() {
    let w = world().await;
    let (agent, _) = w.builder;
    let resp = send(
        w.server.addr,
        "POST",
        &format!("/agents/{agent}/contexts/preview"),
        &[
            ("Cookie", &w.server.cookie),
            ("X-Requested-With", "aurora"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&[("name", "Docs"), ("instructions", "Be brief.")]),
    )
    .await;
    assert_eq!(resp.status, 200);
    let expected =
        aurora_store::prompt::render_context_layer(&aurora_store::prompt::ContextLayer {
            name: "Docs".into(),
            resumed: false,
            instructions: Some("Be brief.".into()),
            standing_sent: None,
        })
        .unwrap();
    assert_eq!(resp.body, expected);
    // Without the script's header a session cannot post.
    let resp = send(
        w.server.addr,
        "POST",
        &format!("/agents/{agent}/contexts/preview"),
        &[
            ("Cookie", &w.server.cookie),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "name=a",
    )
    .await;
    assert_ne!(resp.status, 200);
    w.server.shutdown().await;
}

#[tokio::test]
async fn the_api_deletes_an_unused_context_and_refuses_a_used_unarchived_one() {
    let w = world().await;
    let fresh = w.make("Fresh", "").await.id;
    let used = w.make("Used", "").await.id;
    w.run(used, 1, Some(None)).await;
    let (status, _) = w
        .server
        .api("DELETE", &format!("/contexts/{used}"), Value::Null)
        .await;
    assert_eq!(status, 409);
    let (status, _) = w
        .server
        .api("DELETE", &format!("/contexts/{fresh}"), Value::Null)
        .await;
    assert_eq!(status, 204);
    let (status, _) = w
        .server
        .api("GET", &format!("/contexts/{fresh}"), Value::Null)
        .await;
    assert_eq!(status, 404);
    w.server.shutdown().await;
}

#[tokio::test]
async fn the_table_scrolls_inside_a_wrapper_and_a_refused_form_keeps_what_was_typed() {
    let w = world().await;
    let (agent, _) = w.builder;
    w.make("Docs", "Short.").await;
    let page = w
        .server
        .page(&format!("/agents/{agent}/contexts"))
        .await
        .body;
    assert!(
        page.contains(r#"<div class="table-wrap"><table"#),
        "the table sits in a scroll wrapper"
    );
    assert!(!page.contains("<th>"), "every header cell has a scope");
    assert!(page.contains(r#"<th scope="col">"#));

    let id = request_id(&page);
    let resp = w
        .server
        .post(
            &format!("/agents/{agent}/contexts"),
            &[
                ("name", ""),
                ("instructions", "Keep this text <b>"),
                ("request_id", &id),
            ],
        )
        .await;
    assert!(resp.status >= 400, "{}", resp.body);
    assert!(resp.body.contains("Keep this text &lt;b&gt;"));
    assert!(resp.body.contains("role=\"alert\""));
    assert!(resp.body.contains("data-open-on-load"));
    assert!(resp.body.contains("(required)") && resp.body.contains("(optional)"));
    w.server.shutdown().await;
}
